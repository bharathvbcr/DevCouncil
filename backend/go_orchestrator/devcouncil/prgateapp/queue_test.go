package prgateapp

import (
	"context"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestFileJobStoreCrashRestartDurability(t *testing.T) {
	ctx := context.Background()
	storePath := filepath.Join(t.TempDir(), "durable-queue.json")

	now := time.Date(2026, 12, 13, 18, 0, 0, 0, time.UTC)
	store1, err := NewFileJobStore(FileJobStoreConfig{
		Path: storePath,
		Now:  func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("NewFileJobStore(1): %v", err)
	}

	dup, err := store1.RecordDelivery(ctx, "deliv-restart-1", time.Hour)
	if err != nil || dup {
		t.Fatalf("RecordDelivery first: dup=%v err=%v", dup, err)
	}

	enq, err := store1.EnqueueJob(ctx, ReviewJob{
		DeliveryID:     "deliv-restart-1",
		Kind:           JobKindPullRequest,
		Lane:           LaneFlex,
		InstallationID: 777,
		Owner:          "acme",
		Repo:           "widget",
		PullNumber:     42,
		BaseSHA:        testBaseSHA,
		HeadSHA:        testHeadSHA,
	})
	if err != nil {
		t.Fatalf("EnqueueJob: %v", err)
	}

	if err := store1.UpsertPRState(ctx, PRReviewState{
		InstallationID:  777,
		Owner:           "acme",
		Repo:            "widget",
		PullNumber:      42,
		LastReviewedSHA: testBaseSHA,
		StickyCommentID: 9001,
		ActiveHeadSHA:   testHeadSHA,
		BaseSHA:         testBaseSHA,
		HeadRef:         "feat/queue",
	}); err != nil {
		t.Fatalf("UpsertPRState: %v", err)
	}

	// Simulate process restart by opening a fresh FileJobStore against the same path.
	store2, err := NewFileJobStore(FileJobStoreConfig{
		Path: storePath,
		Now:  func() time.Time { return now.Add(time.Minute) },
	})
	if err != nil {
		t.Fatalf("NewFileJobStore(2): %v", err)
	}

	// Delivery deduplication must survive restart.
	dupAfterRestart, err := store2.RecordDelivery(ctx, "deliv-restart-1", time.Hour)
	if err != nil || !dupAfterRestart {
		t.Fatalf("expected delivery deduplication to survive restart, dup=%v err=%v", dupAfterRestart, err)
	}

	// Queued job must survive restart and be claimable.
	claimed, ok, err := store2.ClaimJob(ctx, "worker-restarted", []InferenceLane{LaneFlex}, time.Minute)
	if err != nil || !ok {
		t.Fatalf("expected queued job to survive restart: ok=%v err=%v", ok, err)
	}
	if claimed.ID != enq.Job.ID || claimed.HeadSHA != testHeadSHA {
		t.Fatalf("unexpected claimed job after restart: %+v", claimed)
	}

	// Per-PR review state must survive restart.
	st, ok, err := store2.GetPRState(ctx, PRKey{InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 42})
	if err != nil || !ok {
		t.Fatalf("expected PR state to survive restart: ok=%v err=%v", ok, err)
	}
	if st.LastReviewedSHA != testBaseSHA || st.StickyCommentID != 9001 || st.ActiveHeadSHA != testHeadSHA {
		t.Fatalf("unexpected PR state after restart: %+v", st)
	}
}

func TestFileJobStoreHeadSHACoalescing(t *testing.T) {
	ctx := context.Background()
	store := NewMemoryJobStore(64)

	sha1 := strings.Repeat("a", 40)
	sha2 := strings.Repeat("b", 40)
	sha3 := strings.Repeat("c", 40)

	r1, err := store.EnqueueJob(ctx, ReviewJob{
		DeliveryID: "d1", Kind: JobKindPullRequest, Lane: LaneFlex,
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 7,
		BaseSHA: testBaseSHA, HeadSHA: sha1,
	})
	if err != nil {
		t.Fatalf("enqueue 1: %v", err)
	}
	r2, err := store.EnqueueJob(ctx, ReviewJob{
		DeliveryID: "d2", Kind: JobKindPullRequest, Lane: LaneFlex,
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 7,
		BaseSHA: testBaseSHA, HeadSHA: sha2,
	})
	if err != nil {
		t.Fatalf("enqueue 2: %v", err)
	}
	if len(r2.SupersededIDs) != 1 || r2.SupersededIDs[0] != r1.Job.ID {
		t.Fatalf("expected push 2 to supersede push 1 (%s), got %v", r1.Job.ID, r2.SupersededIDs)
	}
	r3, err := store.EnqueueJob(ctx, ReviewJob{
		DeliveryID: "d3", Kind: JobKindPullRequest, Lane: LaneFlex,
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 7,
		BaseSHA: testBaseSHA, HeadSHA: sha3,
	})
	if err != nil {
		t.Fatalf("enqueue 3: %v", err)
	}
	if len(r3.SupersededIDs) != 1 || r3.SupersededIDs[0] != r2.Job.ID {
		t.Fatalf("expected push 3 to supersede push 2 (%s), got %v", r2.Job.ID, r3.SupersededIDs)
	}

	j1, _, _ := store.GetJob(ctx, r1.Job.ID)
	j2, _, _ := store.GetJob(ctx, r2.Job.ID)
	if j1.Status != JobStatusSuperseded || j2.Status != JobStatusSuperseded {
		t.Fatalf("expected earlier jobs superseded, got j1=%s j2=%s", j1.Status, j2.Status)
	}

	// Only sha3 should be claimed; second ClaimJob must return false.
	claimed, ok, err := store.ClaimJob(ctx, "w1", []InferenceLane{LaneFlex}, time.Minute)
	if err != nil || !ok || claimed.HeadSHA != sha3 {
		t.Fatalf("expected only latest head SHA %s claimed, got ok=%v err=%v job=%+v", sha3, ok, err, claimed)
	}
	if _, ok2, _ := store.ClaimJob(ctx, "w1", []InferenceLane{LaneFlex}, time.Minute); ok2 {
		t.Fatalf("expected no additional queued jobs after coalescing")
	}
}

func TestFileJobStoreLeaseTimeoutReclamation(t *testing.T) {
	ctx := context.Background()
	var mu sync.Mutex
	clock := time.Date(2026, 12, 13, 18, 0, 0, 0, time.UTC)
	now := func() time.Time {
		mu.Lock()
		defer mu.Unlock()
		return clock
	}
	advance := func(d time.Duration) {
		mu.Lock()
		defer mu.Unlock()
		clock = clock.Add(d)
	}

	store, err := NewFileJobStore(FileJobStoreConfig{Now: now})
	if err != nil {
		t.Fatalf("NewFileJobStore: %v", err)
	}

	_, err = store.EnqueueJob(ctx, ReviewJob{
		DeliveryID: "d-lease", Kind: JobKindPullRequest, Lane: LaneFlex,
		InstallationID: 777, Owner: "acme", Repo: "widget", PullNumber: 9,
		BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, MaxAttempts: 2,
	})
	if err != nil {
		t.Fatalf("EnqueueJob: %v", err)
	}

	// Worker 1 claims with 30s lease and crashes without completing.
	j1, ok, err := store.ClaimJob(ctx, "worker-1", []InferenceLane{LaneFlex}, 30*time.Second)
	if err != nil || !ok || j1.Attempts != 1 {
		t.Fatalf("worker-1 claim failed: ok=%v err=%v job=%+v", ok, err, j1)
	}

	// Before expiry, worker 2 cannot claim it.
	advance(10 * time.Second)
	if _, ok, _ := store.ClaimJob(ctx, "worker-2", []InferenceLane{LaneFlex}, 30*time.Second); ok {
		t.Fatalf("worker-2 must not steal active lease")
	}

	// After lease expiry, worker 2 reclaims the job.
	advance(25 * time.Second)
	j2, ok, err := store.ClaimJob(ctx, "worker-2", []InferenceLane{LaneFlex}, 30*time.Second)
	if err != nil || !ok || j2.ID != j1.ID || j2.Attempts != 2 || j2.LeaseOwner != "worker-2" {
		t.Fatalf("worker-2 failed to reclaim expired lease: ok=%v err=%v job=%+v", ok, err, j2)
	}

	// Worker 1 trying to complete after losing lease must fail with ErrLeaseLost.
	if err := store.CompleteJob(ctx, j1.ID, "worker-1"); err != ErrLeaseLost {
		t.Fatalf("expected ErrLeaseLost for stale worker-1, got %v", err)
	}

	// Worker 2 completes cleanly.
	if err := store.CompleteJob(ctx, j2.ID, "worker-2"); err != nil {
		t.Fatalf("worker-2 CompleteJob: %v", err)
	}
}

func TestSQLJobStoreDialectRebindAndSchema(t *testing.T) {
	pg := &SQLJobStore{dialect: DialectPostgres}
	gotPG := pg.rebind("SELECT * FROM pr_review_jobs WHERE status = ? AND lane = ?")
	wantPG := "SELECT * FROM pr_review_jobs WHERE status = $1 AND lane = $2"
	if gotPG != wantPG {
		t.Fatalf("postgres rebind mismatch:\n got: %s\nwant: %s", gotPG, wantPG)
	}

	sq := &SQLJobStore{dialect: DialectSQLite}
	gotSQ := sq.rebind("SELECT * FROM pr_review_jobs WHERE status = ? AND lane = ?")
	if gotSQ != "SELECT * FROM pr_review_jobs WHERE status = ? AND lane = ?" {
		t.Fatalf("sqlite rebind mutated query: %s", gotSQ)
	}

	stmts := pg.SchemaStatements()
	joined := strings.Join(stmts, "\n")
	for _, table := range []string{"pr_deliveries", "pr_review_jobs", "pr_review_state", "last_reviewed_sha", "sticky_comment_id", "lease_expires_at_unix"} {
		if !strings.Contains(joined, table) {
			t.Fatalf("schema missing expected identifier %q", table)
		}
	}
}

func TestParseSlashCommand(t *testing.T) {
	cases := []struct {
		body     string
		wantOK   bool
		wantCmd  SlashCommand
		wantArgs string
	}{
		{"/review", true, SlashCommandReview, ""},
		{"\n  /DESCRIBE  ", true, SlashCommandDescribe, ""},
		{"/autofix", true, SlashCommandAutoFix, ""},
		{"/ask Why does ClaimJob reclaim expired leases?", true, SlashCommandAsk, "Why does ClaimJob reclaim expired leases?"},
		{"LGTM! Nice work.", false, SlashCommandNone, ""},
		{"/merge", false, SlashCommandNone, ""}, // strictly excluded!
		{"/approve", false, SlashCommandNone, ""},
	}
	for _, tc := range cases {
		got, ok := ParseSlashCommand(tc.body)
		if ok != tc.wantOK || got.Command != tc.wantCmd || got.Args != tc.wantArgs {
			t.Fatalf("ParseSlashCommand(%q) = (%+v, %v), want (%q, %q, %v)", tc.body, got, ok, tc.wantCmd, tc.wantArgs, tc.wantOK)
		}
	}
}
