package prgateapp

import (
	"context"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

func TestSQLitePRStateStoreWALMigrationAndRestartPersistence(t *testing.T) {
	ctx := context.Background()
	dbPath := filepath.Join(t.TempDir(), "state", "prgate.sqlite")

	store, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("OpenSQLitePRStateStore: %v", err)
	}

	mode, err := store.JournalMode(ctx)
	if err != nil {
		t.Fatalf("JournalMode: %v", err)
	}
	if mode != "wal" {
		t.Fatalf("journal_mode = %q, want %q", mode, "wal")
	}

	ver, err := store.SchemaVersion(ctx)
	if err != nil {
		t.Fatalf("SchemaVersion: %v", err)
	}
	if ver != currentStateSchemaVersion {
		t.Fatalf("schema version = %d, want %d", ver, currentStateSchemaVersion)
	}

	key := PRStateKey{InstallationID: 777, RepositoryID: 42, PullNumber: 19}
	want := PRStateRecord{
		InstallationID:   key.InstallationID,
		RepositoryID:     key.RepositoryID,
		PullNumber:       key.PullNumber,
		LastReviewedSHA:  "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		LastBaseSHA:      "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
		CanonicalPatchID: "cccccccccccccccccccccccccccccccccccccccc",
		FilePatchIDs: map[string]string{
			"a.go": "1111111111111111111111111111111111111111",
			"b.go": "2222222222222222222222222222222222222222",
		},
		LastConclusion: "success",
		UpdatedAt:      time.Now().UTC().Truncate(time.Nanosecond),
	}
	if err := store.UpsertPRState(ctx, want); err != nil {
		t.Fatalf("UpsertPRState: %v", err)
	}
	if err := store.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}

	// Reopen to verify idempotent migration and persistence across restarts.
	reopened, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("reopen OpenSQLitePRStateStore: %v", err)
	}
	defer reopened.Close()

	got, ok, err := reopened.GetPRState(ctx, key)
	if err != nil || !ok {
		t.Fatalf("GetPRState after reopen: ok=%v err=%v", ok, err)
	}
	if got.LastReviewedSHA != want.LastReviewedSHA ||
		got.LastBaseSHA != want.LastBaseSHA ||
		got.CanonicalPatchID != want.CanonicalPatchID ||
		got.LastConclusion != want.LastConclusion ||
		!maps.Equal(got.FilePatchIDs, want.FilePatchIDs) {
		t.Fatalf("state mismatch after reopen:\n got: %+v\nwant: %+v", got, want)
	}
}

func TestSQLitePRStateStoreConcurrentWorkers(t *testing.T) {
	ctx := context.Background()
	dbPath := filepath.Join(t.TempDir(), "concurrent.sqlite")
	store, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("OpenSQLitePRStateStore: %v", err)
	}
	defer store.Close()

	const workers = 16
	const iters = 15
	var wg sync.WaitGroup
	errCh := make(chan error, workers*iters)

	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func(workerID int) {
			defer wg.Done()
			for i := 0; i < iters; i++ {
				key := PRStateKey{
					InstallationID: 100,
					RepositoryID:   200,
					PullNumber:     workerID + 1,
				}
				rec := PRStateRecord{
					InstallationID:   key.InstallationID,
					RepositoryID:     key.RepositoryID,
					PullNumber:       key.PullNumber,
					LastReviewedSHA:  fmt.Sprintf("%040x", workerID*100+i),
					LastBaseSHA:      "1111111111111111111111111111111111111111",
					CanonicalPatchID: fmt.Sprintf("%040x", i),
					FilePatchIDs:     map[string]string{"file.go": fmt.Sprintf("%040x", i)},
					LastConclusion:   "success",
					UpdatedAt:        time.Now().UTC(),
				}
				if err := store.UpsertPRState(ctx, rec); err != nil {
					errCh <- err
					return
				}
				if _, ok, err := store.GetPRState(ctx, key); err != nil || !ok {
					errCh <- fmt.Errorf("GetPRState worker=%d ok=%v err=%v", workerID, ok, err)
					return
				}
				delivID := fmt.Sprintf("deliv-%d-%d", workerID, i)
				seen, err := store.RecordDelivery(ctx, delivID, time.Now().UTC().Add(time.Hour))
				if err != nil || seen {
					errCh <- fmt.Errorf("RecordDelivery(%s) seen=%v err=%v", delivID, seen, err)
					return
				}
				if i%5 == 0 {
					if err := store.Prune(ctx, time.Now().UTC(), DefaultClosedPRTTL); err != nil {
						errCh <- err
						return
					}
				}
			}
		}(w)
	}
	wg.Wait()
	close(errCh)

	for err := range errCh {
		t.Fatalf("concurrent store error: %v", err)
	}
}

func TestSQLitePRStateStoreTTLPruning(t *testing.T) {
	ctx := context.Background()
	dbPath := filepath.Join(t.TempDir(), "prune.sqlite")
	store, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("OpenSQLitePRStateStore: %v", err)
	}
	defer store.Close()

	baseNow := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)
	store.now = func() time.Time { return baseNow }

	// Seed 3 PR records: old closed, recent closed, and open.
	oldClosed := PRStateKey{InstallationID: 1, RepositoryID: 10, PullNumber: 1}
	recentClosed := PRStateKey{InstallationID: 1, RepositoryID: 10, PullNumber: 2}
	stillOpen := PRStateKey{InstallationID: 1, RepositoryID: 10, PullNumber: 3}

	for _, k := range []PRStateKey{oldClosed, recentClosed, stillOpen} {
		if err := store.UpsertPRState(ctx, PRStateRecord{
			InstallationID:  k.InstallationID,
			RepositoryID:    k.RepositoryID,
			PullNumber:      k.PullNumber,
			LastReviewedSHA: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
			LastConclusion:  "success",
			UpdatedAt:       baseNow,
		}); err != nil {
			t.Fatalf("UpsertPRState(%+v): %v", k, err)
		}
	}

	if err := store.MarkPRClosed(ctx, oldClosed, baseNow.Add(-45*24*time.Hour)); err != nil {
		t.Fatalf("MarkPRClosed old: %v", err)
	}
	if err := store.MarkPRClosed(ctx, recentClosed, baseNow.Add(-2*24*time.Hour)); err != nil {
		t.Fatalf("MarkPRClosed recent: %v", err)
	}

	// Seed 2 deliveries: expired and active.
	if seen, err := store.RecordDelivery(ctx, "deliv-expired", baseNow.Add(-time.Minute)); err != nil || seen {
		t.Fatalf("RecordDelivery expired: seen=%v err=%v", seen, err)
	}
	if seen, err := store.RecordDelivery(ctx, "deliv-active", baseNow.Add(time.Hour)); err != nil || seen {
		t.Fatalf("RecordDelivery active: seen=%v err=%v", seen, err)
	}

	if err := store.Prune(ctx, baseNow, 30*24*time.Hour); err != nil {
		t.Fatalf("Prune: %v", err)
	}

	if _, ok, err := store.GetPRState(ctx, oldClosed); err != nil || ok {
		t.Fatalf("expected old closed PR to be pruned, got ok=%v err=%v", ok, err)
	}
	if _, ok, err := store.GetPRState(ctx, recentClosed); err != nil || !ok {
		t.Fatalf("expected recent closed PR to remain, got ok=%v err=%v", ok, err)
	}
	if _, ok, err := store.GetPRState(ctx, stillOpen); err != nil || !ok {
		t.Fatalf("expected open PR to remain, got ok=%v err=%v", ok, err)
	}

	// Expired delivery should be pruned (re-inserting returns seen=false);
	// active delivery should still be deduplicated (seen=true).
	if seen, err := store.RecordDelivery(ctx, "deliv-expired", baseNow.Add(time.Hour)); err != nil || seen {
		t.Fatalf("expected expired delivery to be pruned, got seen=%v err=%v", seen, err)
	}
	if seen, err := store.RecordDelivery(ctx, "deliv-active", baseNow.Add(time.Hour)); err != nil || !seen {
		t.Fatalf("expected active delivery to remain seen=true, got seen=%v err=%v", seen, err)
	}
}

func TestDeliveryCacheRestartPersistenceAndCorruptFileRejected(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "deliveries.sqlite")
	store1, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("OpenSQLitePRStateStore: %v", err)
	}
	cache1 := NewPersistentDeliveryCache(time.Hour, 100, store1)
	if cache1.SeenOrRecord("deliv-restart-1") {
		t.Fatal("expected first observation to return false")
	}
	if err := store1.Close(); err != nil {
		t.Fatalf("Close store1: %v", err)
	}

	// Simulate single-replica restart with a new store and cache.
	store2, err := OpenSQLitePRStateStore(dbPath)
	if err != nil {
		t.Fatalf("reopen store2: %v", err)
	}
	defer store2.Close()
	cache2 := NewPersistentDeliveryCache(time.Hour, 100, store2)
	if !cache2.SeenOrRecord("deliv-restart-1") {
		t.Fatal("expected delivery ID to remain deduplicated after restart")
	}

	// Removing delivery clears it from SQLite too.
	cache2.Remove("deliv-restart-1")
	if cache2.SeenOrRecord("deliv-restart-1") {
		t.Fatal("expected removed delivery ID to be accepted on redelivery")
	}

	// Corrupt SQLite file returns a clear error on Open.
	corruptPath := filepath.Join(t.TempDir(), "corrupt.sqlite")
	if err := os.WriteFile(corruptPath, []byte("this is not a valid sqlite database"), 0o600); err != nil {
		t.Fatalf("write corrupt file: %v", err)
	}
	if _, err := OpenSQLitePRStateStore(corruptPath); err == nil {
		t.Fatal("expected OpenSQLitePRStateStore to fail on corrupt file")
	}
}
