package components

import (
	"os"
	"path/filepath"
	"testing"
)

func TestManagedReleaseSwitchRollbackAndCarryForward(t *testing.T) {
	src := checkout(t)
	prefix := t.TempDir()
	legacyHome := t.TempDir()

	// Release 1: install devmap.
	cs1, err := Resolve([]string{"devmap"})
	if err != nil {
		t.Fatal(err)
	}
	if err := Install(cs1, Options{
		Prefix:     prefix,
		SourceRoot: src,
		Runner:     &cargoRunner{t: t, src: src},
		Prober:     healthyProber{},
		LookPath:   noPath,
		LegacyHome: legacyHome,
	}); err != nil {
		t.Fatal(err)
	}
	st1, err := LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	rel1 := st1.ActiveRelease
	if rel1 == "" {
		t.Fatal("expected active release after first install")
	}
	if got := CurrentReleaseID(prefix); got != rel1 {
		t.Fatalf("CurrentReleaseID = %q, want %q", got, rel1)
	}
	// Mark release 1 binary content so we can verify rollback restores exact bytes.
	rel1Devmap := filepath.Join(ReleaseBinDir(prefix, rel1), rustBinaryName("devmap"))
	if err := os.WriteFile(rel1Devmap, []byte("devmap-v1"), 0o755); err != nil {
		t.Fatal(err)
	}

	// Release 2: install dcstore; devmap must carry forward into release 2.
	cs2, err := Resolve([]string{"dcstore"})
	if err != nil {
		t.Fatal(err)
	}
	if err := Install(cs2, Options{
		Prefix:     prefix,
		SourceRoot: src,
		Runner:     &cargoRunner{t: t, src: src},
		Prober:     healthyProber{},
		LookPath:   noPath,
		LegacyHome: legacyHome,
	}); err != nil {
		t.Fatal(err)
	}
	st2, err := LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	rel2 := st2.ActiveRelease
	if rel2 == "" || rel2 == rel1 {
		t.Fatalf("expected new active release, got %q (prev %q)", rel2, rel1)
	}
	if st2.PreviousRelease != rel1 {
		t.Fatalf("PreviousRelease = %q, want %q", st2.PreviousRelease, rel1)
	}
	if got, err := os.ReadFile(filepath.Join(ActiveBinDir(prefix), rustBinaryName("devmap"))); err != nil || string(got) != "devmap-v1" {
		t.Fatalf("carried-forward devmap = %q, %v", got, err)
	}
	if got, err := os.ReadFile(filepath.Join(ActiveBinDir(prefix), rustBinaryName("dcstore"))); err != nil || string(got) != "built dcstore" {
		t.Fatalf("dcstore in release 2 = %q, %v", got, err)
	}

	// Simulated mid-install failure on Release 3: current must stay on rel2.
	cs3, _ := Resolve([]string{"devmap", "dcverify"})
	err = Install(cs3, Options{
		Prefix:     prefix,
		SourceRoot: src,
		Runner:     &cargoRunner{t: t, src: src},
		Prober:     sickProber{sick: "dcverify", reply: `{"id":"dcverify"}`},
		LookPath:   noPath,
		LegacyHome: legacyHome,
	})
	if err == nil {
		t.Fatal("expected simulated mid-install failure")
	}
	if got := CurrentReleaseID(prefix); got != rel2 {
		t.Fatalf("failed upgrade moved current to %q, want %q", got, rel2)
	}

	// Rollback via CLI: switches current back to rel1 and updates receipt.
	code := runInstall([]string{"--rollback", "--prefix", prefix, "--json"}, Options{})
	if code != 0 {
		t.Fatalf("runInstall --rollback exited %d", code)
	}
	if got := CurrentReleaseID(prefix); got != rel1 {
		t.Fatalf("after rollback CurrentReleaseID = %q, want %q", got, rel1)
	}
	stAfter, err := LoadState(prefix)
	if err != nil {
		t.Fatal(err)
	}
	if stAfter.ActiveRelease != rel1 || stAfter.PreviousRelease != rel2 {
		t.Fatalf("receipt after rollback: active=%q prev=%q, want active=%q prev=%q", stAfter.ActiveRelease, stAfter.PreviousRelease, rel1, rel2)
	}
	// dcstore was only in rel2, so it must no longer appear in rel1's active bin.
	if _, err := os.Stat(filepath.Join(ActiveBinDir(prefix), rustBinaryName("dcstore"))); !os.IsNotExist(err) {
		t.Fatalf("dcstore should not exist after rollback to rel1, stat err = %v", err)
	}
}

func TestPruneReleasesRetainsAtLeastTwoAndPinned(t *testing.T) {
	prefix := t.TempDir()
	ids := []string{"v0.1.0-1", "v0.1.0-2", "v0.1.0-3", "v0.1.0-4", "v0.1.0-5"}
	for _, id := range ids {
		if err := os.MkdirAll(ReleaseBinDir(prefix, id), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	pruned, err := PruneReleases(prefix, 2, "v0.1.0-1")
	if err != nil {
		t.Fatal(err)
	}
	if len(pruned) != 2 {
		t.Fatalf("pruned = %v, want 2 pruned releases", pruned)
	}
	remaining, err := ListReleases(prefix)
	if err != nil {
		t.Fatal(err)
	}
	if len(remaining) < 2 {
		t.Fatalf("remaining = %v, must keep at least 2 releases", remaining)
	}
	// Pinned v0.1.0-1 must still exist.
	if _, err := os.Stat(ReleaseBinDir(prefix, "v0.1.0-1")); err != nil {
		t.Fatalf("pinned release was pruned: %v", err)
	}
}

func TestDetectAndCleanLegacyBinaries(t *testing.T) {
	src := checkout(t)
	prefix := t.TempDir()
	legacyHome := t.TempDir()

	// Plant legacy copies across ~/.local/bin, ~/.cargo/bin, ~/go/bin.
	legacyPaths := []string{
		filepath.Join(legacyHome, ".local", "bin", rustBinaryName("devmap")),
		filepath.Join(legacyHome, ".cargo", "bin", rustBinaryName("devmap")),
		filepath.Join(legacyHome, "go", "bin", rustBinaryName("devmap")),
	}
	for _, p := range legacyPaths {
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte("legacy"), 0o755); err != nil {
			t.Fatal(err)
		}
	}

	cs, _ := Resolve([]string{"devmap"})
	if err := Install(cs, Options{
		Prefix:     prefix,
		SourceRoot: src,
		Runner:     &cargoRunner{t: t, src: src},
		Prober:     healthyProber{},
		LookPath:   noPath,
		LegacyHome: legacyHome,
	}); err != nil {
		t.Fatal(err)
	}
	detected := DetectLegacyBinaries(ActiveBinDir(prefix), []string{rustBinaryName("devmap")}, legacyHome)
	if len(detected) != 3 {
		t.Fatalf("detected %d legacy copies, want 3: %+v", len(detected), detected)
	}

	// Re-run with CleanLegacy=true: all 3 legacy copies should be removed.
	if err := Install(cs, Options{
		Prefix:      prefix,
		SourceRoot:  src,
		Runner:      &cargoRunner{t: t, src: src},
		Prober:      healthyProber{},
		LookPath:    noPath,
		LegacyHome:  legacyHome,
		CleanLegacy: true,
	}); err != nil {
		t.Fatal(err)
	}
	for _, p := range legacyPaths {
		if _, err := os.Stat(p); !os.IsNotExist(err) {
			t.Fatalf("legacy binary %s was not cleaned: %v", p, err)
		}
	}
}
