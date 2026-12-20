package prgateapp

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func locateDevMapBinary(t *testing.T) string {
	t.Helper()
	candidates := []string{
		os.Getenv("DEVMAP_BIN"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "release", "devmap"),
	}
	for _, c := range candidates {
		if c == "" {
			continue
		}
		abs, err := filepath.Abs(c)
		if err != nil {
			continue
		}
		if info, err := os.Stat(abs); err == nil && !info.IsDir() {
			return abs
		}
	}
	t.Skip("devmap binary not built; skipping Stage 2 AST dedup integration test")
	return ""
}

func runGitTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func TestRunLocalDedupWithDevMap_Stage2ASTTypes(t *testing.T) {
	devmapBin := locateDevMapBinary(t)
	repoDir := t.TempDir()

	runGitTest(t, repoDir, "init", "-b", "main")
	runGitTest(t, repoDir, "config", "user.email", "test@example.com")
	runGitTest(t, repoDir, "config", "user.name", "Test")

	baseRS := `pub fn compute_score(items: &[i64], factor: i64) -> i64 {
    let mut total: i64 = 0;
    for value in items {
        if *value > 0 {
            total += (*value) * factor;
        } else {
            total -= *value;
        }
    }
    if total > 1000 {
        return 1000;
    }
    total
}
`
	if err := os.WriteFile(filepath.Join(repoDir, "lib.rs"), []byte(baseRS), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitTest(t, repoDir, "add", "lib.rs")
	runGitTest(t, repoDir, "commit", "-m", "base")
	baseSHA := runGitTest(t, repoDir, "rev-parse", "HEAD")

	commitBranch := func(branch, content string) string {
		runGitTest(t, repoDir, "checkout", "-B", branch, baseSHA)
		if err := os.WriteFile(filepath.Join(repoDir, "lib.rs"), []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
		runGitTest(t, repoDir, "add", "lib.rs")
		runGitTest(t, repoDir, "commit", "-m", branch)
		return runGitTest(t, repoDir, "rev-parse", "HEAD")
	}

	targetContent := `pub fn compute_score(items: &[i64], factor: i64) -> i64 {
    let mut total: i64 = 1;
    for value in items {
        if *value > 0 {
            total += (*value) * factor + 2;
        } else {
            total -= *value;
        }
    }
    if total > 2000 {
        return 2000;
    }
    total
}
`
	commentEdited := `pub fn compute_score(items: &[i64], factor: i64) -> i64 {
    // Comment-only difference breaks git patch-id but matches Type-1 AST
    let mut total: i64 = 1;
    for value in items {
        if *value > 0 {
            total += (*value) * factor + 2;
        } else {
            total -= *value;
        }
    }
    if total > 2000 {
        return 2000;
    }
    total
}
`
	renamedVar := `pub fn compute_score(items: &[i64], factor: i64) -> i64 {
    let mut acc: i64 = 1;
    for elem in items {
        if *elem > 0 {
            acc += (*elem) * factor + 2;
        } else {
            acc -= *elem;
        }
    }
    if acc > 2000 {
        return 2000;
    }
    acc
}
`
	nearClone := `pub fn compute_score(items: &[i64], factor: i64) -> i64 {
    let mut total: i64 = 1;
    let bonus: i64 = 3;
    for value in items {
        if *value > 0 {
            total += (*value) * factor + 2;
        } else {
            total -= *value;
        }
    }
    if total > 2000 {
        return 2000;
    }
    total + bonus
}
`

	targetSHA := commitBranch("pr-target", targetContent)
	commentSHA := commitBranch("pr-comment", commentEdited)
	renameSHA := commitBranch("pr-rename", renamedVar)
	nearSHA := commitBranch("pr-near", nearClone)

	siblings := []SiblingPR{
		{Number: 101, HeadSHA: commentSHA, BaseSHA: baseSHA, OverlappingPaths: []string{"lib.rs"}},
		{Number: 102, HeadSHA: renameSHA, BaseSHA: baseSHA, OverlappingPaths: []string{"lib.rs"}},
		{Number: 103, HeadSHA: nearSHA, BaseSHA: baseSHA, OverlappingPaths: []string{"lib.rs"}},
	}

	report := runLocalDedupWithDevMap(
		context.Background(),
		repoDir,
		os.Environ(),
		devmapBin,
		baseSHA,
		targetSHA,
		"main",
		siblings,
		len(siblings),
		nil,
	)

	if len(report.Overlaps) != 3 {
		t.Fatalf("expected 3 overlaps, got %d: %+v", len(report.Overlaps), report.Overlaps)
	}

	// PR #101: Type-1 exact AST duplicate (comment-edited) -> safe auto-close.
	ov101 := report.Overlaps[0]
	if !ov101.Type1ASTDuplicate || !ov101.DuplicatePatch || !ov101.SafeAutoClose {
		t.Errorf("PR #101 expected Type-1 safe duplicate, got %+v", ov101)
	}
	if ov101.ASTMatchKind != "type1_exact" {
		t.Errorf("PR #101 expected ast_match_kind=type1_exact, got %q", ov101.ASTMatchKind)
	}

	// PR #102: Type-2 structural match (variable rename) -> advisory only, SafeAutoClose=false.
	ov102 := report.Overlaps[1]
	if !ov102.Type2StructuralMatch || ov102.DuplicatePatch || ov102.SafeAutoClose {
		t.Errorf("PR #102 expected Type-2 advisory match without auto-close, got %+v", ov102)
	}
	if ov102.ASTMatchKind != "type2_structural" {
		t.Errorf("PR #102 expected ast_match_kind=type2_structural, got %q", ov102.ASTMatchKind)
	}

	// PR #103: Type-3 MinHash near-clone -> advisory only with similarity score, SafeAutoClose=false.
	ov103 := report.Overlaps[2]
	if !ov103.Type3NearClone || ov103.DuplicatePatch || ov103.SafeAutoClose {
		t.Errorf("PR #103 expected Type-3 advisory near-clone without auto-close, got %+v", ov103)
	}
	if ov103.SimilarityScore < 0.60 {
		t.Errorf("PR #103 expected similarity >= 0.60, got %v", ov103.SimilarityScore)
	}
}
