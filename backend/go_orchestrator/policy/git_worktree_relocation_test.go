package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func runPolicyTestGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_TERMINAL_PROMPT=0", "GIT_CONFIG_NOSYSTEM=1")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v in %s failed: %v\n%s", args, dir, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

// longTempDir is t.TempDir() as git writes it: Windows may hand out its short
// name (`RUNNER~1`).
func longTempDir(t *testing.T) string {
	t.Helper()
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestSameRegisteredWorktreeRepairsRelocatedLegacyWorktree(t *testing.T) {
	tmp := longTempDir(t)
	volA := filepath.Join(tmp, "vol-a")
	volB := filepath.Join(tmp, "vol-b")
	repoA := filepath.Join(volA, "repo")
	wtA := filepath.Join(volA, "wt-legacy")
	if err := os.MkdirAll(repoA, 0o755); err != nil {
		t.Fatal(err)
	}

	runPolicyTestGit(t, repoA, "init", "-q")
	runPolicyTestGit(t, repoA, "config", "user.name", "Test")
	runPolicyTestGit(t, repoA, "config", "user.email", "test@example.com")
	if err := os.WriteFile(filepath.Join(repoA, "f.txt"), []byte("hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runPolicyTestGit(t, repoA, "add", "f.txt")
	runPolicyTestGit(t, repoA, "commit", "-q", "-m", "init")
	// Explicitly create with absolute paths (legacy behavior).
	runPolicyTestGit(t, repoA, "worktree", "add", "--no-relative-paths", "-b", "legacy", wtA, "HEAD")

	// Simulate relocating the entire workspace volume from vol-a to vol-b.
	if err := os.Rename(volA, volB); err != nil {
		t.Fatalf("relocate volume: %v", err)
	}
	repoB := filepath.Join(volB, "repo")
	wtB := filepath.Join(volB, "wt-legacy")

	// Confirm the .git file still carries the stale absolute path before admission.
	rawBefore, err := os.ReadFile(filepath.Join(wtB, ".git"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(rawBefore), filepath.ToSlash(volA)) { // git writes `/` everywhere
		t.Fatalf("expected stale absolute gitdir pointing to %s, got %q", volA, string(rawBefore))
	}

	got, ok := SameRegisteredWorktree(repoB, wtB)
	if !ok {
		t.Fatalf("expected SameRegisteredWorktree to repair and admit relocated worktree %s", wtB)
	}
	wantCanon, _ := filepath.EvalSymlinks(wtB)
	if got != wantCanon {
		t.Fatalf("SameRegisteredWorktree = %q, want %q", got, wantCanon)
	}

	// Verify git commands now succeed inside the repaired worktree.
	status := runPolicyTestGit(t, wtB, "status", "--porcelain")
	if status != "" {
		t.Fatalf("expected clean status after repair, got %q", status)
	}
}

func TestSameRegisteredWorktreeRefusesForgedOrActiveHijack(t *testing.T) {
	tmp := t.TempDir()
	repo := filepath.Join(tmp, "repo")
	wtLive := filepath.Join(tmp, "wt-live")
	forged := filepath.Join(tmp, "forged-wt")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(forged, 0o755); err != nil {
		t.Fatal(err)
	}

	runPolicyTestGit(t, repo, "init", "-q")
	runPolicyTestGit(t, repo, "config", "user.name", "Test")
	runPolicyTestGit(t, repo, "config", "user.email", "test@example.com")
	if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte("hi\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runPolicyTestGit(t, repo, "add", "f.txt")
	runPolicyTestGit(t, repo, "commit", "-q", "-m", "init")
	runPolicyTestGit(t, repo, "worktree", "add", "-b", "live", wtLive, "HEAD")

	// Forged checkout pointing at a non-existent old path whose leaf matches the LIVE worktree.
	fakeStale := filepath.Join(tmp, "nonexistent-mount", "repo", ".git", "worktrees", "wt-live")
	if err := os.WriteFile(filepath.Join(forged, ".git"), []byte("gitdir: "+fakeStale+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	if got, ok := SameRegisteredWorktree(repo, forged); ok {
		t.Fatalf("forged checkout must NOT hijack active worktree, got %q", got)
	}
	// Active worktree must remain intact and admitted.
	if _, ok := SameRegisteredWorktree(repo, wtLive); !ok {
		t.Fatalf("live worktree must remain registered and admitted")
	}
}
