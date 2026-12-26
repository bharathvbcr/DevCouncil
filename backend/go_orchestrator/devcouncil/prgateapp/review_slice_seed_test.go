package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// TestRunReviewSliceStartsFromTheBaseSnapshot: with the base commit's index
// cached, mapping a review resolves only what the pull request changed, and
// still answers for the head.
func TestRunReviewSliceStartsFromTheBaseSnapshot(t *testing.T) {
	realDevMap := testsupport.Devmap(t)
	ctx := context.Background()
	fx := newGitHTTPFixture(t, "ghs_seed_token")
	defer fx.server.Close()
	var baseSHA string
	for i := range 6 {
		baseSHA = fx.commitFile(fmt.Sprintf("src/mod_%d.py", i), fmt.Sprintf("def leaf_%d(x):\n    return x + %d\n\ndef caller_%d(x):\n    return leaf_%d(x)\n", i, i, i, i), "base")
	}
	snapCache, err := NewSnapshotCache(t.TempDir(), 64<<20)
	if err != nil {
		t.Fatal(err)
	}
	client := devmap.New(realDevMap, fx.workDir)
	if _, err := client.Build(ctx, 0); err != nil {
		t.Fatal(err)
	}
	st, err := client.Status(ctx)
	if err != nil {
		t.Fatal(err)
	}
	headSHA := fx.commitFile("src/mod_5.py", "def leaf_5(x):\n    return x + 555\n\ndef caller_5(x):\n    return leaf_5(x)\n", "head")
	runGit(t, fx.workDir, "push", "--quiet", fx.bareDir, "HEAD:refs/heads/main")

	// The wrapper keeps what each build says about itself.
	builds := filepath.Join(t.TempDir(), "builds.json")
	wrapper := filepath.Join(t.TempDir(), "devmap-tee")
	script := fmt.Sprintf("#!/bin/sh\ncase \" $* \" in\n  *\" build \"*) out=$(%q \"$@\"); code=$?; printf '%%s' \"$out\" > %q; printf '%%s' \"$out\"; exit $code ;;\nesac\nexec %q \"$@\"\n", realDevMap, builds, realDevMap)
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	req := RunRequest{
		InstallationID: 701, Owner: "acme", Repo: "seed", PullNumber: 5, CloneURL: fx.cloneURL, InstallToken: "ghs_seed_token",
		BaseRef: "main", BaseSHA: baseSHA, HeadSHA: headSHA,
	}
	slice := func() (InternalReviewSlice, bool) {
		t.Helper()
		runner := &CLIRunner{DevMapBin: wrapper, BuildIndex: true, SnapshotCache: snapCache}
		got, err := runner.RunReviewSlice(ctx, req, devmap.SlicePROptions{})
		if err != nil {
			t.Fatal(err)
		}
		raw, err := os.ReadFile(builds)
		if err != nil {
			t.Fatal(err)
		}
		var report struct {
			DeltaIndexUsed bool `json:"delta_index_used"`
		}
		if err := json.Unmarshal(raw, &report); err != nil {
			t.Fatalf("%v in %s", err, raw)
		}
		return got, report.DeltaIndexUsed
	}

	cold, delta := slice()
	if delta {
		t.Fatal("nothing is cached yet, so the build cannot have been a delta")
	}
	key := SnapshotKey{
		InstallationID: req.InstallationID, Owner: req.Owner, Repo: req.Repo, BaseSHA: baseSHA,
		DevMapVersion: st.BinaryVersion, SchemaVersion: st.ExpectedSchemaVersion,
	}
	if err := snapCache.Put(key, filepath.Dir(devmap.StorePath(fx.workDir))); err != nil {
		t.Fatal(err)
	}
	// The checkout the index was made in still exists, so DevMap refuses the
	// restored copy. The slice is then built from nothing, as before.
	if _, delta := slice(); delta {
		t.Fatal("expected a cold build while the base checkout exists")
	}
	if err := os.RemoveAll(fx.workDir); err != nil {
		t.Fatal(err)
	}
	warm, delta := slice()
	if !delta {
		t.Error("the build did not start from the cached base index")
	}
	coldJSON, _ := json.Marshal(BuildReviewDispatchSlices(cold))
	warmJSON, _ := json.Marshal(BuildReviewDispatchSlices(warm))
	if string(coldJSON) != string(warmJSON) || len(warm.Slice.Symbols) == 0 {
		t.Errorf("seeding changed the slice:\ncold %s\nwarm %s", coldJSON, warmJSON)
	}
}
