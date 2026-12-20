package prgateapp

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// TestRunLocalDedupGoType1FallbackWithoutDevMap pins the pure-Go Type-1
// fallback used when no DevMap fingerprint is available: a comment-only
// sibling is a safe duplicate, while a rename (Type-2) and a sibling touching
// an extra file are not.
func TestRunLocalDedupGoType1FallbackWithoutDevMap(t *testing.T) {
	repoDir := t.TempDir()
	gitExec := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repoDir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}

	gitExec("init", "-b", "main")
	baseSrc := `package calc

func WeightedSum(items []int, factor int) int {
	total := 0
	for _, v := range items {
		if v > 0 {
			total += v * factor
		} else {
			total -= v
		}
	}
	return total
}
`
	if err := os.WriteFile(filepath.Join(repoDir, "calc.go"), []byte(baseSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "extra.go"), []byte("package calc\n\nconst Version = 1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("add", ".")
	gitExec("commit", "-m", "base")
	baseSHA := gitExec("rev-parse", "HEAD")

	// Target PR: logic change in calc.go.
	gitExec("checkout", "-b", "pr-target", baseSHA)
	targetSrc := strings.Replace(baseSrc, "total += v * factor", "total += (v + 1) * factor", 1)
	if err := os.WriteFile(filepath.Join(repoDir, "calc.go"), []byte(targetSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "target logic fix")
	targetSHA := gitExec("rev-parse", "HEAD")

	// Sibling #201: comment + whitespace only difference from target PR -> MUST be flagged as duplicate.
	gitExec("checkout", "-b", "pr-comment-dup", baseSHA)
	commentDupSrc := strings.Replace(
		targetSrc,
		"total += (v + 1) * factor",
		"// offset positive values by 1 before scaling\n\t\t\ttotal += (v + 1) * factor /* scale */",
		1,
	)
	if err := os.WriteFile(filepath.Join(repoDir, "calc.go"), []byte(commentDupSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "comment-edited duplicate")
	commentDupSHA := gitExec("rev-parse", "HEAD")

	// Sibling #202: rename-only (Type-2: `total` -> `acc`) -> MUST NOT be flagged as duplicate.
	gitExec("checkout", "-b", "pr-rename", baseSHA)
	renameSrc := strings.ReplaceAll(targetSrc, "total", "acc")
	if err := os.WriteFile(filepath.Join(repoDir, "calc.go"), []byte(renameSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "renamed local variable")
	renameSHA := gitExec("rev-parse", "HEAD")

	// Sibling #203: partial overlap (same comment-edited calc.go PLUS extra.go) -> MUST NOT be flagged as duplicate.
	gitExec("checkout", "-b", "pr-partial", baseSHA)
	if err := os.WriteFile(filepath.Join(repoDir, "calc.go"), []byte(commentDupSrc), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repoDir, "extra.go"), []byte("package calc\n\nconst Version = 2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	gitExec("commit", "-am", "partial overlap with extra file")
	partialSHA := gitExec("rev-parse", "HEAD")

	gitExec("checkout", "--detach", targetSHA)

	noAuthEnv := append(allowlistedSubprocessEnv(t.TempDir(), t.TempDir()),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	// Confirm git patch-id --stable actually differs between target and comment-edited duplicate.
	pidTarget, err := computeGitPatchID(context.Background(), repoDir, noAuthEnv, baseSHA, targetSHA)
	if err != nil {
		t.Fatalf("target patch-id: %v", err)
	}
	pidComment, err := computeGitPatchID(context.Background(), repoDir, noAuthEnv, baseSHA, commentDupSHA)
	if err != nil {
		t.Fatalf("comment dup patch-id: %v", err)
	}
	if pidTarget == pidComment {
		t.Fatalf("expected git patch-id --stable to differ on comment edit, both got %s", pidTarget)
	}

	report := runLocalDedup(
		context.Background(),
		repoDir,
		noAuthEnv,
		baseSHA,
		targetSHA,
		"main",
		[]SiblingPR{
			{Number: 201, HeadSHA: commentDupSHA, OverlappingPaths: []string{"calc.go"}},
			{Number: 202, HeadSHA: renameSHA, OverlappingPaths: []string{"calc.go"}},
			{Number: 203, HeadSHA: partialSHA, OverlappingPaths: []string{"calc.go"}},
		},
		3,
		nil,
	)

	if len(report.Degraded) != 0 {
		t.Fatalf("expected clean dedup report, got degraded=%v", report.Degraded)
	}
	byNum := make(map[int]SiblingOverlap, len(report.Overlaps))
	for _, ov := range report.Overlaps {
		byNum[ov.Number] = ov
	}

	ov201, ok := byNum[201]
	if !ok || !ov201.DuplicatePatch || !ov201.Type1ASTDuplicate || !ov201.SafeAutoClose {
		t.Fatalf("PR #201 (comment-only diff) must be flagged as exact semantic duplicate, got %+v", ov201)
	}
	if ov202 := byNum[202]; ov202.DuplicatePatch || ov202.Type1ASTDuplicate || ov202.SafeAutoClose {
		t.Fatalf("PR #202 (rename-only Type-2) must NOT be flagged as duplicate, got %+v", ov202)
	}
	if ov203 := byNum[203]; ov203.DuplicatePatch || ov203.Type1ASTDuplicate || ov203.SafeAutoClose {
		t.Fatalf("PR #203 (partial overlap with extra.go) must NOT be flagged as duplicate, got %+v", ov203)
	}
}
