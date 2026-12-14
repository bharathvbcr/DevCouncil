package devcouncil_test

import (
	"context"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestNewRegistryAndEnsureStoreWireRemoteOwnershipAndDeltaBroker(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("gates:\n  mode: enforce\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:     "T-LIVE-DELTA",
		Title:  "Edit auth handler",
		Status: "ready",
		Scope:  `{"planned_files":[{"path":"src/auth.rs","allowed_change":"modify"}]}`,
	})

	// 1. NewRegistry attaches non-nil RemoteOwnershipTracker and DeltaBroker.
	reg := devcouncil.NewRegistry(root, client, nil)
	t.Cleanup(reg.Close)
	if reg.Lease == nil || reg.Lease.RemoteOwnership == nil {
		t.Fatalf("NewRegistry left Lease.RemoteOwnership nil")
	}
	if reg.DeltaBroker == nil {
		t.Fatalf("NewRegistry left DeltaBroker nil")
	}
	// Stub Waylode checker clean so only the live DeltaBroker frame triggers the block.
	reg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{}, nil
	}

	spaceKey := []byte("0123456789abcdef0123456789abcdef")
	repoHash := strings.Repeat("b", 64)
	reg.Lease.RemoteOwnership.ConfigureSpaceKey(spaceKey, repoHash)

	// Publish a live opaque delta frame through the wired DeltaBroker.
	digest := devcouncil.ScopedPathDigest(spaceKey, repoHash, "src/auth.rs")
	if _, err := reg.DeltaBroker.Publish(devcouncil.PublishDeltaRequest{
		SpaceID:      "space-live",
		DeviceID:     "dev-remote-peer",
		KeyEpoch:     1,
		EnvelopeB64:  base64.StdEncoding.EncodeToString([]byte("sealed-envelope")),
		ScopeDigests: []string{digest},
	}); err != nil {
		t.Fatalf("publish live frame: %v", err)
	}

	blocked := call(t, reg, "devcouncil_checkout_task", map[string]any{
		"task_id":   "T-LIVE-DELTA",
		"client_id": "dev-local",
	})
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_conflict" {
		t.Fatalf("expected live delta frame to block checkout in enforce mode, got %v", blocked)
	}

	// 2. Remote SSE stream wiring via DEVCOUNCIL_DELTA_BROKER_URL also blocks checkout.
	remoteBroker := devcouncil.NewDeltaBroker(nil)
	srv := httptest.NewServer(remoteBroker.Handler())
	t.Cleanup(srv.Close)

	t.Setenv("DEVCOUNCIL_DELTA_BROKER_URL", srv.URL)
	t.Setenv("DEVCOUNCIL_DELTA_BROKER_SPACE", "space-sse")
	t.Setenv("DEVCOUNCIL_DELTA_SPACE_KEY", hex.EncodeToString(spaceKey))
	t.Setenv("DEVCOUNCIL_DELTA_REPO_HASH", repoHash)

	lazyReg := devcouncil.NewRegistry(root, nil, nil)
	t.Cleanup(lazyReg.Close)
	lazyReg.OpenStore = func() *store.Client { return client }
	lazyReg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{}, nil
	}

	if _, err := remoteBroker.Publish(devcouncil.PublishDeltaRequest{
		SpaceID:      "space-sse",
		DeviceID:     "dev-sse-peer",
		KeyEpoch:     1,
		EnvelopeB64:  base64.StdEncoding.EncodeToString([]byte("sealed-sse")),
		ScopeDigests: []string{digest},
	}); err != nil {
		t.Fatalf("publish sse frame: %v", err)
	}

	deadline := time.Now().Add(3 * time.Second)
	for {
		conflicts := lazyReg.Lease.RemoteOwnership.ConflictsForPaths("dev-local", []string{"src/auth.rs"})
		if len(conflicts) > 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("remote SSE stream did not deliver opaque frame to RemoteOwnershipTracker in time")
		}
		time.Sleep(25 * time.Millisecond)
	}

	sseBlocked := call(t, lazyReg, "devcouncil_checkout_task", map[string]any{
		"task_id":   "T-LIVE-DELTA",
		"client_id": "dev-local",
	})
	if sseBlocked["ok"] != false || sseBlocked["code"] != "remote_symbol_conflict" {
		t.Fatalf("expected SSE delta frame to block checkout via ensureStore, got %v", sseBlocked)
	}
}

func TestRemoteOwnershipMatchesAllPlannedFilesAndScopeJudgeGlobs(t *testing.T) {
	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	// Static planned_files only names docs/readme.md; dynamically append a glob
	// pattern src/*.rs via AppendPlannedFiles so AllPlannedFiles() includes it.
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:     "T-GLOB-GRANT",
		Title:  "Dynamic glob scope",
		Status: "ready",
		Scope:  `{"planned_files":[{"path":"docs/readme.md","allowed_change":"modify"}]}`,
	})
	initLease, err := client.Acquire(context.Background(), store.AcquireRequest{
		TaskID: "T-GLOB-GRANT", Owner: "seeder", ClientID: "seeder", TTL: time.Minute,
	})
	if err != nil {
		t.Fatalf("acquire for append: %v", err)
	}
	if _, err := client.AppendPlannedFiles(context.Background(), "T-GLOB-GRANT", initLease.Token, []dc.PlannedFile{
		{Path: "src/*.rs", AllowedChange: dc.ChangeModify},
	}); err != nil {
		t.Fatalf("append planned glob: %v", err)
	}
	if _, err := client.Release(context.Background(), "T-GLOB-GRANT", initLease.Token); err != nil {
		t.Fatalf("release after append: %v", err)
	}

	tracker := devcouncil.NewRemoteOwnershipTracker(time.Minute)
	tracker.SetRepoRoot(t.TempDir())
	tracker.RecordRemoteEdit(devcouncil.RemoteSymbolEdit{
		DeviceID: "dev-remote",
		Handle:   "bob",
		Path:     "src/auth.rs",
		Symbols:  []string{"verify_jwt"},
		Seq:      3,
	})

	svc := &devcouncil.LeaseService{
		Store:           client,
		Root:            t.TempDir(),
		GateMode:        "enforce",
		RemoteOwnership: tracker,
		CollisionChecker: func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
			return &devcouncil.RemoteCollisionReport{}, nil
		},
	}

	blocked := svc.Checkout(context.Background(), "T-GLOB-GRANT", "dev-local", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_conflict" {
		t.Fatalf("expected dynamically granted glob scope to match remote edit, got %v", blocked)
	}
}

func TestWaylodeMCPCollisionCheckerForwardsPlannedPathsAndFailsClosed(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	// 1. Missing waylode-mcp in enforce mode fails closed with remote_collision_checker_unavailable.
	emptyPathDir := t.TempDir()
	t.Setenv("PATH", emptyPathDir)
	t.Setenv("HOME", t.TempDir())
	t.Setenv("WAYLODE_MCP_BIN", "")

	svcMissing := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	blockedMissing := svcMissing.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blockedMissing["ok"] != false || blockedMissing["code"] != "remote_collision_checker_unavailable" {
		t.Fatalf("expected remote_collision_checker_unavailable when waylode-mcp is absent in enforce mode, got %v", blockedMissing)
	}

	// Explicit offline opt-out in .devcouncil/config.yaml allows checkout without waylode-mcp.
	cfgDir := filepath.Join(svcMissing.Root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("gates:\n  mode: enforce\n  remote_collision: offline\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	optedOut := svcMissing.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if optedOut["ok"] != true {
		t.Fatalf("expected explicit gates.remote_collision=offline opt-out to succeed, got %v", optedOut)
	}

	// 2. Present waylode-mcp receives planned_paths and exit code 3 partial result blocks + surfaces remote_blast_error.
	binDir := t.TempDir()
	argsLog := filepath.Join(binDir, "args.txt")
	fakeBin := filepath.Join(binDir, "waylode-mcp")
	script := `#!/bin/sh
printf '%s\n' "$@" > "` + argsLog + `"
printf '{"remote_collisions":[],"remote_blast":[],"remote_blast_error":"graph walk timed out"}\n'
exit 3
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir)

	svcPartial := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	blockedPartial := svcPartial.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blockedPartial["ok"] != false || blockedPartial["code"] != "remote_symbol_collision" {
		t.Fatalf("expected exit-3 partial blast error to block in enforce mode, got %v", blockedPartial)
	}
	if blockedPartial["remote_blast_error"] != "graph walk timed out" {
		t.Fatalf("expected remote_blast_error in blocked checkout payload, got %v", blockedPartial)
	}

	loggedArgs, err := os.ReadFile(argsLog)
	if err != nil {
		t.Fatalf("read args log: %v", err)
	}
	if !strings.Contains(string(loggedArgs), `planned_paths=["src/auth.rs"]`) {
		t.Fatalf("waylode-mcp was not passed planned_paths: %s", string(loggedArgs))
	}

	// Waiving the partial blast error still surfaces remote_blast_error in the success payload.
	waivedPartial := svcPartial.CheckoutWithWaiver(context.Background(), "T-SYM", "agent-1", "claude", false, &devcouncil.CollisionWaiver{
		Reason:   "Verified no overlapping edits manually",
		Approver: "alice",
	})
	if waivedPartial["ok"] != true {
		t.Fatalf("expected waived checkout to succeed, got %v", waivedPartial)
	}
	if waivedPartial["remote_blast_error"] != "graph walk timed out" {
		t.Fatalf("expected remote_blast_error preserved in waived checkout payload, got %v", waivedPartial)
	}
}

func TestCheckoutBlocksOnMatchedRemoteBlastInEnforceMode(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteBlast: []devcouncil.RemoteBlast{
				{
					Path:           "src/caller.rs",
					BecauseOf:      []string{"src/auth.rs"},
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					SourceSymbol:   "login_route",
					TargetSymbol:   "handle_login",
					CollisionKind:  "shared_symbol",
				},
			},
		}, nil
	}

	blocked := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_collision" {
		t.Fatalf("expected matched RemoteBlast to block in enforce mode, got %v", blocked)
	}
	blasts, ok := blocked["remote_blast"].([]devcouncil.RemoteBlast)
	if !ok || len(blasts) != 1 || blasts[0].Path != "src/caller.rs" {
		t.Fatalf("expected remote_blast in blocked payload, got %#v", blocked["remote_blast"])
	}
}

func TestCheckoutWaiverPersistsLinkedRequirementEvidenceAndUnblocksVerify(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("gates:\n  mode: enforce\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:     "T-WAIVER-REQ",
		Title:  "Waiver provenance test",
		Status: "ready",
		Scope:  `{"planned_files":[{"path":"src/auth.rs","allowed_change":"modify"}],"requirement_ids":["REQ-42"]}`,
	})
	sql := `INSERT INTO requirements (id,title,description,priority,source,acceptance_criteria_json) VALUES ('REQ-42','Auth safety','','high','user','[]');`
	if out, err := exec.Command(testsupport.Tool(t, "sqlite3"), client.DB, sql).CombinedOutput(); err != nil {
		t.Fatalf("seed requirement: %v %s", err, out)
	}

	reg := devcouncil.NewRegistry(root, client, nil)
	t.Cleanup(reg.Close)
	reg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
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

	// Plain force=true via MCP tool must fail.
	forced := call(t, reg, "devcouncil_checkout_task", map[string]any{
		"task_id":   "T-WAIVER-REQ",
		"client_id": "agent-1",
		"force":     true,
	})
	if forced["ok"] != false || forced["code"] != "remote_symbol_collision" {
		t.Fatalf("expected MCP force=true without waiver to fail, got %v", forced)
	}

	// Explicit waiver via MCP tool succeeds and persists Requirement-linked Evidence.
	waived := call(t, reg, "devcouncil_checkout_task", map[string]any{
		"task_id":                   "T-WAIVER-REQ",
		"client_id":                 "agent-1",
		"collision_waiver_reason":   "Coordinated with bob in #eng-auth",
		"collision_waiver_approver": "tech-lead",
	})
	if waived["ok"] != true {
		t.Fatalf("expected MCP checkout with waiver to succeed, got %v", waived)
	}
	if waived["collision_waiver_id"] == nil {
		t.Fatalf("expected collision_waiver_id in checkout payload, got %v", waived)
	}

	rows, _, err := client.EvidenceList(context.Background(), "T-WAIVER-REQ")
	if err != nil {
		t.Fatalf("EvidenceList: %v", err)
	}
	foundLinked := false
	for _, row := range rows {
		if row.Type == "remote_collision_waiver" && row.RequirementID == "REQ-42" {
			var doc map[string]any
			if err := json.Unmarshal([]byte(row.DataJSON), &doc); err != nil {
				t.Fatalf("unmarshal evidence data: %v", err)
			}
			if doc["approver"] == "tech-lead" && doc["reason"] == "Coordinated with bob in #eng-auth" {
				foundLinked = true
			}
		}
	}
	if !foundLinked {
		t.Fatalf("expected persisted remote_collision_waiver linked to REQ-42, got %+v", rows)
	}

	// Verify sees the persisted waiver and does NOT emit remote_symbol_collision.
	res, err := reg.Lease.CheckRemoteCollisionsForVerify(context.Background(), "T-WAIVER-REQ")
	if err != nil {
		t.Fatalf("CheckRemoteCollisionsForVerify: %v", err)
	}
	if res == nil || !res.Waived || res.WaiverID <= 0 {
		t.Fatalf("expected verify check to recognize persisted waiver, got %+v", res)
	}
}

func TestVerifyTaskFailsClosedOnUnwaivedRemoteCollisionAndDegradedChecker(t *testing.T) {
	root := t.TempDir()
	cfgDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(cfgDir, "config.yaml"), []byte("gates:\n  mode: enforce\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:     "T-VER-RC",
		Title:  "Verify remote collision",
		Status: "ready",
		Scope:  `{"planned_files":[{"path":"src/auth.rs","allowed_change":"modify"}]}`,
	})

	reg := devcouncil.NewRegistry(root, client, nil)
	t.Cleanup(reg.Close)
	// Clean during checkout so we obtain a valid lease token.
	reg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{}, nil
	}
	co := call(t, reg, "devcouncil_checkout_task", map[string]any{
		"task_id":   "T-VER-RC",
		"client_id": "agent-1",
	})
	if co["ok"] != true {
		t.Fatalf("checkout failed: %v", co)
	}
	token := co["lease_token"].(string)

	// 1. Remote collision appears before verify -> verify emits blocking remote_symbol_collision gap.
	reg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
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
	ver1 := call(t, reg, "devcouncil_verify_task", map[string]any{
		"task_id":     "T-VER-RC",
		"lease_token": token,
	})
	if ver1["passed"] != false {
		t.Fatalf("expected verify to fail on unwaived remote collision, got %v", ver1)
	}
	foundCollisionGap := false
	if blocking, ok := ver1["blocking_gaps"].([]any); ok {
		for _, item := range blocking {
			if m, ok := item.(map[string]any); ok && m["gap_type"] == "remote_symbol_collision" {
				foundCollisionGap = true
			}
		}
	}
	if !foundCollisionGap {
		t.Fatalf("expected blocking remote_symbol_collision gap in verify payload, got %v", ver1["blocking_gaps"])
	}

	// 2. Checker degrades -> verify emits blocking remote_collision_degraded gap.
	reg.Lease.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return nil, devcouncil.ErrRemoteCollisionCheckerUnavailable
	}
	ver2 := call(t, reg, "devcouncil_verify_task", map[string]any{
		"task_id":     "T-VER-RC",
		"lease_token": token,
	})
	if ver2["passed"] != false {
		t.Fatalf("expected verify to fail on degraded collision checker, got %v", ver2)
	}
	foundDegradedGap := false
	if blocking, ok := ver2["blocking_gaps"].([]any); ok {
		for _, item := range blocking {
			if m, ok := item.(map[string]any); ok && m["gap_type"] == "remote_collision_degraded" {
				foundDegradedGap = true
			}
		}
	}
	if !foundDegradedGap {
		t.Fatalf("expected blocking remote_collision_degraded gap in verify payload, got %v", ver2["blocking_gaps"])
	}
}

func TestWaylodeMCPCollisionCheckerRefusesRepoLocalAndRejectsNullJSON(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}

	// 1. A waylode-mcp binary inside the repository under analysis is refused.
	repoRoot := t.TempDir()
	repoBinDir := filepath.Join(repoRoot, "bin")
	if err := os.MkdirAll(repoBinDir, 0o755); err != nil {
		t.Fatal(err)
	}
	repoBin := filepath.Join(repoBinDir, "waylode-mcp")
	if err := os.WriteFile(repoBin, []byte("#!/bin/sh\nprintf '{}'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", repoBinDir)
	t.Setenv("HOME", t.TempDir())
	t.Setenv("WAYLODE_MCP_BIN", "")

	if _, err := devcouncil.WaylodeMCPCollisionChecker(context.Background(), repoRoot, []string{"src/auth.rs"}); err == nil {
		t.Fatalf("expected WaylodeMCPCollisionChecker to refuse repository-local waylode-mcp on PATH")
	}

	// 2. JSON `null` output from waylode-mcp fails closed instead of passing as clean.
	extDir := t.TempDir()
	nullBin := filepath.Join(extDir, "waylode-mcp")
	if err := os.WriteFile(nullBin, []byte("#!/bin/sh\nprintf 'null\\n'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if _, err := devcouncil.WaylodeMCPCollisionCheckerWithBinary(context.Background(), nullBin, repoRoot, []string{"src/auth.rs"}); err == nil {
		t.Fatalf("expected WaylodeMCPCollisionCheckerWithBinary to reject JSON null output")
	}
}
