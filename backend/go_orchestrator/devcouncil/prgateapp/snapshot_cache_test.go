package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func makeFakeSQLiteStoreDir(t *testing.T, payload string, withSidecars bool) string {
	t.Helper()
	dir := t.TempDir()
	dbBytes := append(append([]byte(nil), sqliteHeaderMagic...), []byte(payload)...)
	if err := os.WriteFile(filepath.Join(dir, snapshotStoreFileName), dbBytes, 0o600); err != nil {
		t.Fatalf("write fake devmap.sqlite: %v", err)
	}
	if withSidecars {
		if err := os.WriteFile(filepath.Join(dir, snapshotStoreFileName+".csr"), []byte("csr-"+payload), 0o600); err != nil {
			t.Fatalf("write fake .csr: %v", err)
		}
		if err := os.WriteFile(filepath.Join(dir, snapshotStoreFileName+".artifacts.json"), []byte(`{"gen":1}`), 0o600); err != nil {
			t.Fatalf("write fake .artifacts.json: %v", err)
		}
	}
	return dir
}

func TestSnapshotCacheAtomicPublishReadOnlyAndReload(t *testing.T) {
	cacheDir := t.TempDir()
	cache, err := NewSnapshotCache(cacheDir, 10<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	key := SnapshotKey{
		InstallationID: 42,
		Owner:          "Acme",
		Repo:           "Demo",
		BaseSHA:        testBaseSHA,
		DevMapVersion:  "0.1.0",
		SchemaVersion:  30,
	}
	srcDir := makeFakeSQLiteStoreDir(t, "hello-world-index", true)
	if err := cache.Put(key, srcDir); err != nil {
		t.Fatalf("Put: %v", err)
	}
	if cache.Len() != 1 {
		t.Fatalf("Len() = %d, want 1", cache.Len())
	}

	// Verify no .tmp-* staging directories remain and files are stored read-only (0o444).
	snapDir, ok := cache.SnapshotDir(key)
	if !ok {
		t.Fatalf("expected SnapshotDir to find published key")
	}
	entries, err := os.ReadDir(filepath.Dir(snapDir))
	if err != nil {
		t.Fatalf("ReadDir snapshots: %v", err)
	}
	for _, de := range entries {
		if strings.HasPrefix(de.Name(), ".tmp-") {
			t.Fatalf("unexpected leftover staging dir %q", de.Name())
		}
	}
	for _, name := range []string{snapshotStoreFileName, snapshotStoreFileName + ".csr", snapshotManifestFileName} {
		info, err := os.Stat(filepath.Join(snapDir, name))
		if err != nil {
			t.Fatalf("stat %s: %v", name, err)
		}
		if info.Mode().Perm()&0o222 != 0 {
			t.Fatalf("snapshot file %s must be read-only, got mode %o", name, info.Mode().Perm())
		}
	}

	// Restore into a fresh destination dir and verify writable copy + exact content.
	dstDir := filepath.Join(t.TempDir(), ".devmap", "codeintel")
	seeded, err := cache.Restore(key, dstDir)
	if err != nil || !seeded {
		t.Fatalf("Restore = (%v, %v), want (true, nil)", seeded, err)
	}
	dstInfo, err := os.Stat(filepath.Join(dstDir, snapshotStoreFileName))
	if err != nil {
		t.Fatalf("stat restored db: %v", err)
	}
	if dstInfo.Mode().Perm()&0o200 == 0 {
		t.Fatalf("restored db should be owner-writable, got mode %o", dstInfo.Mode().Perm())
	}

	// Reload from disk and verify entry survives restart.
	reloaded, err := NewSnapshotCache(cacheDir, 10<<20)
	if err != nil {
		t.Fatalf("reload SnapshotCache: %v", err)
	}
	if reloaded.Len() != 1 {
		t.Fatalf("reloaded Len() = %d, want 1", reloaded.Len())
	}
}

func TestSnapshotCacheTenantAndVersionIsolation(t *testing.T) {
	cache, err := NewSnapshotCache(t.TempDir(), 10<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	k := SnapshotKey{
		InstallationID: 10,
		Owner:          "acme",
		Repo:           "private-repo",
		BaseSHA:        testBaseSHA,
		DevMapVersion:  "0.1.0",
		SchemaVersion:  30,
	}
	if err := cache.Put(k, makeFakeSQLiteStoreDir(t, "secret-tenant-data", false)); err != nil {
		t.Fatalf("Put: %v", err)
	}

	mismatches := []struct {
		name string
		key  SnapshotKey
	}{
		{"different_installation", SnapshotKey{InstallationID: 11, Owner: k.Owner, Repo: k.Repo, BaseSHA: k.BaseSHA, DevMapVersion: k.DevMapVersion, SchemaVersion: k.SchemaVersion}},
		{"different_owner", SnapshotKey{InstallationID: k.InstallationID, Owner: "other", Repo: k.Repo, BaseSHA: k.BaseSHA, DevMapVersion: k.DevMapVersion, SchemaVersion: k.SchemaVersion}},
		{"different_repo", SnapshotKey{InstallationID: k.InstallationID, Owner: k.Owner, Repo: "other", BaseSHA: k.BaseSHA, DevMapVersion: k.DevMapVersion, SchemaVersion: k.SchemaVersion}},
		{"different_devmap_version", SnapshotKey{InstallationID: k.InstallationID, Owner: k.Owner, Repo: k.Repo, BaseSHA: k.BaseSHA, DevMapVersion: "0.2.0", SchemaVersion: k.SchemaVersion}},
		{"different_schema_version", SnapshotKey{InstallationID: k.InstallationID, Owner: k.Owner, Repo: k.Repo, BaseSHA: k.BaseSHA, DevMapVersion: k.DevMapVersion, SchemaVersion: 31}},
	}
	for _, tc := range mismatches {
		t.Run(tc.name, func(t *testing.T) {
			seeded, err := cache.Restore(tc.key, filepath.Join(t.TempDir(), "dst"))
			if err != nil || seeded {
				t.Fatalf("expected miss for %s, got (%v, %v)", tc.name, seeded, err)
			}
		})
	}
}

func TestSnapshotCacheLRUEvictionUnderDiskBudget(t *testing.T) {
	payload := strings.Repeat("A", 4096)
	src1 := makeFakeSQLiteStoreDir(t, payload, false)
	src2 := makeFakeSQLiteStoreDir(t, strings.Repeat("B", 4096), false)
	src3 := makeFakeSQLiteStoreDir(t, strings.Repeat("C", 4096), false)

	// Measure one entry size, then set maxBytes to hold 2 entries but not 3.
	probeCache, err := NewSnapshotCache(t.TempDir(), 1<<20)
	if err != nil {
		t.Fatalf("probe NewSnapshotCache: %v", err)
	}
	k1 := SnapshotKey{InstallationID: 1, Owner: "o", Repo: "r", BaseSHA: strings.Repeat("1", 40), DevMapVersion: "0.1.0", SchemaVersion: 30}
	if err := probeCache.Put(k1, src1); err != nil {
		t.Fatalf("probe Put: %v", err)
	}
	oneEntryBytes := probeCache.TotalBytes()
	maxBytes := oneEntryBytes*2 + 512

	cache, err := NewSnapshotCache(t.TempDir(), maxBytes)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	k2 := k1
	k2.BaseSHA = strings.Repeat("2", 40)
	k3 := k1
	k3.BaseSHA = strings.Repeat("3", 40)

	if err := cache.Put(k1, src1); err != nil {
		t.Fatalf("Put k1: %v", err)
	}
	if err := cache.Put(k2, src2); err != nil {
		t.Fatalf("Put k2: %v", err)
	}
	// Access k1 so k2 becomes LRU.
	if ok, err := cache.Restore(k1, filepath.Join(t.TempDir(), "r1")); err != nil || !ok {
		t.Fatalf("Restore k1: %v %v", ok, err)
	}
	// Insert k3 -> must evict k2 and stay within maxBytes.
	if err := cache.Put(k3, src3); err != nil {
		t.Fatalf("Put k3: %v", err)
	}
	if cache.TotalBytes() > maxBytes {
		t.Fatalf("TotalBytes() = %d exceeds maxBytes = %d", cache.TotalBytes(), maxBytes)
	}
	if _, ok := cache.SnapshotDir(k2); ok {
		t.Fatalf("expected LRU entry k2 to be evicted")
	}
	if _, ok := cache.SnapshotDir(k1); !ok {
		t.Fatalf("expected MRU entry k1 to remain")
	}
	if _, ok := cache.SnapshotDir(k3); !ok {
		t.Fatalf("expected newly inserted entry k3 to remain")
	}
}

func TestSnapshotCacheFailClosedOnCorruptSnapshot(t *testing.T) {
	cache, err := NewSnapshotCache(t.TempDir(), 10<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	k := SnapshotKey{InstallationID: 1, Owner: "o", Repo: "r", BaseSHA: testBaseSHA, DevMapVersion: "0.1.0", SchemaVersion: 30}
	if err := cache.Put(k, makeFakeSQLiteStoreDir(t, "good-data", true)); err != nil {
		t.Fatalf("Put: %v", err)
	}
	snapDir, ok := cache.SnapshotDir(k)
	if !ok {
		t.Fatalf("expected snapshot to exist")
	}

	// Tamper with the cached devmap.sqlite file on disk.
	dbPath := filepath.Join(snapDir, snapshotStoreFileName)
	if err := os.Chmod(dbPath, 0o600); err != nil {
		t.Fatalf("chmod for tamper: %v", err)
	}
	if err := os.WriteFile(dbPath, []byte("CORRUPTED_BYTES_NOT_SQLITE"), 0o444); err != nil {
		t.Fatalf("tamper db: %v", err)
	}

	dstDir := filepath.Join(t.TempDir(), ".devmap", "codeintel")
	seeded, err := cache.Restore(k, dstDir)
	if seeded || err == nil {
		t.Fatalf("expected fail-closed error on corrupt snapshot, got seeded=%v err=%v", seeded, err)
	}
	if _, statErr := os.Stat(dstDir); !os.IsNotExist(statErr) {
		t.Fatalf("expected corrupt destination %q to be cleaned up, statErr=%v", dstDir, statErr)
	}
	if cache.Len() != 0 {
		t.Fatalf("expected corrupt snapshot to be evicted from cache, Len()=%d", cache.Len())
	}
}

// writeCountingDevMapWrapper creates a wrapper around the real devmap binary
// that appends each invoked subcommand (build, status, merge-queue-plan, ...)
// to logFile before exec'ing the real binary.
func writeCountingDevMapWrapper(t *testing.T, realDevMap, logFile string) string {
	t.Helper()
	wrapper := filepath.Join(t.TempDir(), "devmap-wrapper")
	script := fmt.Sprintf(`#!/bin/sh
sub=""
for arg in "$@"; do
  case "$arg" in
    --*) ;;
    *) sub="$arg"; break ;;
  esac
done
if [ -n "$sub" ]; then
  echo "$sub" >> %q
fi
exec %q "$@"
`, logFile, realDevMap)
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatalf("write devmap wrapper: %v", err)
	}
	return wrapper
}

func countSubcommand(logFile, subcmd string) int {
	b, err := os.ReadFile(logFile)
	if err != nil {
		return 0
	}
	n := 0
	for _, line := range strings.Split(string(b), "\n") {
		if strings.TrimSpace(line) == subcmd {
			n++
		}
	}
	return n
}

func TestStage4ReusesCachedBaseSnapshotWithoutBuildAndStage3SeedsStandaloneStore(t *testing.T) {
	realDevMap := testsupport.Devmap(t)
	fx, baseSHA, headSHA, sibConflictSHA, sibDisjointSHA := setupShiftedOffsetMergeQueueFixture(t)

	// Create a second PR head on the SAME baseSHA to trigger a second Stage 4
	// run and a Stage 3 run seeded from the cached BaseSHA snapshot. Edit only
	// the top of alpha() so 3-way git merge-tree with sibConflictSHA (which
	// edits the bottom of alpha()) merges cleanly and reaches Stage 4.
	runGit(t, fx.workDir, "checkout", "-b", "pr-head-2", baseSHA)
	baseSharedBytes, err := os.ReadFile(filepath.Join(fx.workDir, "src/shared.rs"))
	if err != nil {
		t.Fatalf("read base src/shared.rs: %v", err)
	}
	head2Src := strings.Replace(
		string(baseSharedBytes),
		"    let a = 1;",
		"    let a = 42;",
		1,
	)
	headSHA2 := fx.commitFile("src/shared.rs", head2Src, "second pr on same base")
	fx.pushAll()

	logFile := filepath.Join(t.TempDir(), "devmap.log")
	wrappedDevMap := writeCountingDevMapWrapper(t, realDevMap, logFile)
	snapCache, err := NewSnapshotCache(t.TempDir(), 256<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	// Stage 3 fake devcouncil that:
	//  - records whether devmap.sqlite was ALREADY seeded before Stage 3 ran,
	//  - runs `devmap build .` (incremental when seeded),
	//  - runs `devmap --json prgate-bundle --since <base> --head <head>` and
	//    verifies diff_check and breaking_check both succeed on standalone store.
	seededMarker := filepath.Join(t.TempDir(), "stage3-seeded.log")
	bundleOut := filepath.Join(t.TempDir(), "prgate-bundle.json")
	stage3Bin := filepath.Join(t.TempDir(), "devcouncil-stage3")
	stage3Script := fmt.Sprintf(`#!/bin/sh
set -eu
repo=""
base=""
head=""
json_out=""
devmap_bin=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --json-out) json_out="$2"; shift 2 ;;
    --devmap) devmap_bin="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -f "$repo/.devmap/codeintel/devmap.sqlite" ]; then
  echo "seeded" >> %q
else
  echo "cold" >> %q
fi
(cd "$repo" && "$devmap_bin" build .) >/dev/null
mb="$(git -C "$repo" merge-base "$base" "$head")"
(cd "$repo" && "$devmap_bin" --json prgate-bundle --since "$mb" --head "$head") > %q
cat > "$json_out" <<EOF
{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"$base","head_sha":"$head","merge_base_sha":"$mb"}
EOF
`, seededMarker, seededMarker, bundleOut)
	if err := os.WriteFile(stage3Bin, []byte(stage3Script), 0o755); err != nil {
		t.Fatalf("write stage3Bin: %v", err)
	}

	runner := &CLIRunner{
		DevCouncilBin: stage3Bin,
		DevMapBin:     wrappedDevMap,
		BuildIndex:    true,
		Timeout:       2 * time.Minute,
		SnapshotCache: snapCache,
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()

	// Run 1: Snapshot cache is empty. Stage 3 runs cold, Stage 4 builds BaseSHA
	// and publishes the standalone BaseSHA snapshot into snapCache.
	res1, err := runner.RunSuite(ctx, RunRequest{
		InstallationID: 700,
		Owner:          "acme",
		Repo:           "demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		PullNumber:     10,
		EventType:      "pull_request",
		Siblings: []SiblingPR{
			{Number: 11, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
			{Number: 12, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
		},
	})
	if err != nil {
		t.Fatalf("Run 1 RunSuite failed: %v", err)
	}
	if res1.PRGateErr != nil {
		t.Fatalf("Run 1 PRGateErr: %v", res1.PRGateErr)
	}
	if res1.Dedup.MergeQueuePlan == nil || !res1.Dedup.MergeQueuePlan.Verified || res1.Dedup.MergeQueuePlan.Status != "conflicts" {
		t.Fatalf("Run 1 unexpected Stage 4 plan: %+v", res1.Dedup.MergeQueuePlan)
	}
	if snapCache.Len() != 1 {
		t.Fatalf("expected Stage 4 to publish 1 BaseSHA snapshot, got Len()=%d", snapCache.Len())
	}

	// Reset logFile before Run 2 so we can count exact `build` invocations in Run 2.
	if err := os.WriteFile(logFile, nil, 0o600); err != nil {
		t.Fatalf("reset devmap log: %v", err)
	}

	// Run 2: New headSHA2 on the SAME baseSHA!
	//  - Stage 3 must be seeded from snapCache (1 incremental `build` in Stage 3)
	//    and pass `prgate-bundle` (`diff_check` + `breaking_check`) on standalone store.
	//  - Stage 4 must reuse the cached BaseSHA snapshot with ZERO `build` calls
	//    and still produce a verified non-FIFO MergeQueuePlan!
	res2, err := runner.RunSuite(ctx, RunRequest{
		InstallationID: 700,
		Owner:          "acme",
		Repo:           "demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA2,
		PullNumber:     13,
		EventType:      "pull_request",
		Siblings: []SiblingPR{
			{Number: 11, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
			{Number: 12, BaseSHA: baseSHA, HeadSHA: sibDisjointSHA},
		},
	})
	if err != nil {
		t.Fatalf("Run 2 RunSuite failed: %v", err)
	}
	if res2.PRGateErr != nil {
		t.Fatalf("Run 2 PRGateErr: %v", res2.PRGateErr)
	}
	if res2.Dedup.MergeQueuePlan == nil || !res2.Dedup.MergeQueuePlan.Verified || res2.Dedup.MergeQueuePlan.Status != "conflicts" {
		t.Fatalf("Run 2 expected verified non-FIFO conflicts plan, got %+v", res2.Dedup.MergeQueuePlan)
	}

	// In Run 2, total `devmap build` calls must be exactly 1 (Stage 3 incremental
	// build only; Stage 4 skipped `client.Build` completely!).
	if builds := countSubcommand(logFile, "build"); builds != 1 {
		rawLog, _ := os.ReadFile(logFile)
		t.Fatalf("Run 2 devmap build count = %d, want 1 (Stage 4 must skip client.Build); log:\n%s", builds, string(rawLog))
	}

	// Verify Stage 3 saw "cold" on Run 1 and "seeded" on Run 2.
	seededBytes, err := os.ReadFile(seededMarker)
	if err != nil {
		t.Fatalf("read seeded marker: %v", err)
	}
	lines := strings.Fields(string(seededBytes))
	if len(lines) != 2 || lines[0] != "cold" || lines[1] != "seeded" {
		t.Fatalf("Stage 3 seeding sequence = %v, want [cold seeded]", lines)
	}

	// Verify Stage 3's prgate-bundle (diff-check and breaking-check) succeeded
	// with standalone ReadStore::Plain (no stacked store error).
	bundleRaw, err := os.ReadFile(bundleOut)
	if err != nil {
		t.Fatalf("read prgate-bundle output: %v", err)
	}
	var bundlePayload struct {
		DiffCheckError     *string         `json:"diff_check_error"`
		BreakingCheckError *string         `json:"breaking_check_error"`
		DiffCheck          json.RawMessage `json:"diff_check"`
		BreakingCheck      json.RawMessage `json:"breaking_check"`
	}
	if err := json.Unmarshal(bytes.TrimSpace(bundleRaw), &bundlePayload); err != nil {
		t.Fatalf("unmarshal prgate-bundle output: %v\nraw: %s", err, string(bundleRaw))
	}
	if bundlePayload.DiffCheckError != nil && *bundlePayload.DiffCheckError != "" {
		t.Fatalf("Stage 3 diff_check_error = %q, want empty", *bundlePayload.DiffCheckError)
	}
	if bundlePayload.BreakingCheckError != nil && *bundlePayload.BreakingCheckError != "" {
		t.Fatalf("Stage 3 breaking_check_error = %q, want empty", *bundlePayload.BreakingCheckError)
	}
	if len(bundlePayload.DiffCheck) == 0 || len(bundlePayload.BreakingCheck) == 0 {
		t.Fatalf("expected non-empty diff_check and breaking_check results in prgate-bundle")
	}

	// Directly verify Stage 4 standalone with zero builds when snapshot is cached.
	if err := os.WriteFile(logFile, nil, 0o600); err != nil {
		t.Fatalf("reset devmap log: %v", err)
	}
	req2 := RunRequest{
		InstallationID: 700,
		Owner:          "acme",
		Repo:           "demo",
		CloneURL:       fx.cloneURL,
		BaseRef:        "main",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA2,
		PullNumber:     13,
		EventType:      "pull_request",
		Siblings: []SiblingPR{
			{Number: 11, BaseSHA: baseSHA, HeadSHA: sibConflictSHA},
		},
	}
	checkout, err := runner.prepareCheckout(ctx, req2)
	if err != nil {
		t.Fatalf("prepareCheckout: %v", err)
	}
	defer checkout.cleanup()

	stage4Plan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req2, DedupReport{})
	if stage4Plan == nil || !stage4Plan.Verified || stage4Plan.Status != "conflicts" {
		t.Fatalf("Stage 4 cached snapshot plan = %+v, want verified conflicts", stage4Plan)
	}
	if builds := countSubcommand(logFile, "build"); builds != 0 {
		t.Fatalf("Stage 4 with cached BaseSHA snapshot invoked devmap build %d times, want 0", builds)
	}

	// Ensure Stage 4 also recovers cleanly (fail-closed -> cold build) if the
	// cached snapshot on disk becomes corrupt.
	st, err := devmap.New(realDevMap, filepath.Join(checkout.workDir, "base-worktree")).Status(ctx)
	if err != nil {
		t.Fatalf("status: %v", err)
	}
	key := SnapshotKey{
		InstallationID: 700,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		DevMapVersion:  st.BinaryVersion,
		SchemaVersion:  st.ExpectedSchemaVersion,
	}
	snapDir, ok := snapCache.SnapshotDir(key)
	if !ok {
		t.Fatalf("expected snapshot dir for key %+v", key)
	}
	dbPath := filepath.Join(snapDir, snapshotStoreFileName)
	_ = os.Chmod(dbPath, 0o600)
	if err := os.WriteFile(dbPath, []byte("BROKEN"), 0o444); err != nil {
		t.Fatalf("corrupt cached snapshot: %v", err)
	}
	_ = os.RemoveAll(filepath.Join(checkout.workDir, "base-worktree"))
	if err := os.WriteFile(logFile, nil, 0o600); err != nil {
		t.Fatalf("reset devmap log: %v", err)
	}

	recoveredPlan, _ := runner.runMergeQueuePlanStage(ctx, checkout, req2, DedupReport{})
	if recoveredPlan == nil || !recoveredPlan.Verified || recoveredPlan.Status != "conflicts" {
		t.Fatalf("Stage 4 corrupt-snapshot recovery plan = %+v, want verified conflicts", recoveredPlan)
	}
	if builds := countSubcommand(logFile, "build"); builds != 1 {
		t.Fatalf("Stage 4 corrupt-snapshot recovery should fall back to 1 cold build, got %d", builds)
	}
}
