package gitrev

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
)

func runGitForTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_AUTHOR_NAME=test",
		"GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=test",
		"GIT_COMMITTER_EMAIL=test@example.com",
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func TestMergeTreeCheckCleanAndConflict(t *testing.T) {
	repo := t.TempDir()
	runGitForTest(t, repo, "init", "-b", "main")
	if err := os.WriteFile(filepath.Join(repo, "shared.txt"), []byte("line 1\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "other.txt"), []byte("other\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitForTest(t, repo, "add", ".")
	runGitForTest(t, repo, "commit", "-m", "base")
	baseSHA := runGitForTest(t, repo, "rev-parse", "HEAD")

	// Branch A edits shared.txt line 1.
	runGitForTest(t, repo, "checkout", "-b", "branch-a", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "shared.txt"), []byte("line 1 from A\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitForTest(t, repo, "add", ".")
	runGitForTest(t, repo, "commit", "-m", "branch-a")
	headA := runGitForTest(t, repo, "rev-parse", "HEAD")

	// Branch B edits shared.txt line 1 differently -> conflict with A.
	runGitForTest(t, repo, "checkout", "-b", "branch-b", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "shared.txt"), []byte("line 1 from B\nline 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitForTest(t, repo, "add", ".")
	runGitForTest(t, repo, "commit", "-m", "branch-b")
	headB := runGitForTest(t, repo, "rev-parse", "HEAD")

	// Branch C edits only other.txt -> clean merge with A.
	runGitForTest(t, repo, "checkout", "-b", "branch-c", baseSHA)
	if err := os.WriteFile(filepath.Join(repo, "other.txt"), []byte("other from C\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitForTest(t, repo, "add", ".")
	runGitForTest(t, repo, "commit", "-m", "branch-c")
	headC := runGitForTest(t, repo, "rev-parse", "HEAD")

	ctx := context.Background()

	hasConflict, paths, err := MergeTreeCheck(ctx, repo, nil, baseSHA, headA, headB)
	if err != nil {
		t.Fatalf("MergeTreeCheck conflict failed: %v", err)
	}
	if !hasConflict {
		t.Fatalf("expected conflict between branch-a and branch-b")
	}
	if !reflect.DeepEqual(paths, []string{"shared.txt"}) {
		t.Fatalf("conflict paths = %v, want [shared.txt]", paths)
	}

	hasConflict, paths, err = MergeTreeCheck(ctx, repo, nil, baseSHA, headA, headC)
	if err != nil {
		t.Fatalf("MergeTreeCheck clean failed: %v", err)
	}
	if hasConflict || len(paths) != 0 {
		t.Fatalf("expected clean merge between branch-a and branch-c, got conflict=%v paths=%v", hasConflict, paths)
	}

	// Reject option-like refs.
	if _, _, err := MergeTreeCheck(ctx, repo, nil, "--evil", headA, headB); err == nil {
		t.Fatalf("expected error for option-like baseSHA")
	}
	if _, _, err := MergeTreeCheck(ctx, repo, nil, baseSHA, "-evil", headB); err == nil {
		t.Fatalf("expected error for option-like headA")
	}
	if _, _, err := MergeTreeCheck(ctx, repo, nil, baseSHA, headA, "-evil"); err == nil {
		t.Fatalf("expected error for option-like headB")
	}
}

func TestParseMergeTreeConflictPaths(t *testing.T) {
	stdout := "deadbeef0123456789\nb.txt\na/c.go\n../escape\n/abs\nb.txt\n\nAuto-merging b.txt\n"
	got := ParseMergeTreeConflictPaths(stdout)
	want := []string{"a/c.go", "b.txt"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("ParseMergeTreeConflictPaths = %v, want %v", got, want)
	}
}

// Whether two changes conflict is not for a git the checkout carries to say.
func TestMergeTreeCheckRunsNoGitOfTheCheckout(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the planted git is a shell script")
	}
	repo := t.TempDir()
	runGitForTest(t, repo, "init", "-q")
	runGitForTest(t, repo, "commit", "-q", "--allow-empty", "-m", "one")
	head := runGitForTest(t, repo, "rev-parse", "HEAD")
	bin := filepath.Join(repo, "bin")
	if err := os.Mkdir(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	// #nosec G306 -- an executable stand-in; the execute bit is the point.
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte("#!/bin/sh\necho tree\necho made-up.txt\nexit 1\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	for _, env := range [][]string{nil, os.Environ()} {
		if conflict, paths, err := MergeTreeCheck(t.Context(), repo, env, head, head, head); err != nil || conflict {
			t.Errorf("conflict %v in %v (%v), want none", conflict, paths, err)
		}
	}
}
