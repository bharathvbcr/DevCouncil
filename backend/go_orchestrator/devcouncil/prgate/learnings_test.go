package prgate

import (
	"fmt"
	"strings"
	"testing"
)

func TestParseAndMarshalLearningsYAML(t *testing.T) {
	input := `# Repo-scoped review learnings
version: 1
learnings:
  - id: "lrn-abc123"
    scope: "backend/auth/**"
    category: "style"
    rule: "Ignore missing doc comments on unexported test helpers"
    action: "suppress"
    source_pr: 42
    source_event: "pull_request_review_comment"
    author_role: "MEMBER"
  - scope: "web/**"
    category: "lint"
    rule: "Allow console.warn in dev-only diagnostic helpers"
`
	lf, err := ParseLearnings([]byte(input))
	if err != nil {
		t.Fatalf("ParseLearnings: %v", err)
	}
	if lf.Version != 1 {
		t.Fatalf("got version=%d, want 1", lf.Version)
	}
	if len(lf.Learnings) != 2 {
		t.Fatalf("got %d entries, want 2", len(lf.Learnings))
	}
	if lf.Learnings[0].ID != "lrn-abc123" || lf.Learnings[0].SourcePR != 42 {
		t.Fatalf("unexpected first entry: %+v", lf.Learnings[0])
	}
	if lf.Learnings[1].ID == "" || lf.Learnings[1].Action != "suppress" {
		t.Fatalf("expected generated ID and default action suppress: %+v", lf.Learnings[1])
	}

	marshaled, err := MarshalLearningsYAML(lf)
	if err != nil {
		t.Fatalf("MarshalLearningsYAML: %v", err)
	}
	reparsed, err := ParseLearnings(marshaled)
	if err != nil {
		t.Fatalf("reparse marshaled YAML: %v", err)
	}
	if len(reparsed.Learnings) != 2 {
		t.Fatalf("reparsed count=%d, want 2", len(reparsed.Learnings))
	}
	digest1 := LearningsDigest(marshaled)
	marshaled2, err := MarshalLearningsYAML(reparsed)
	if err != nil {
		t.Fatalf("second marshal: %v", err)
	}
	digest2 := LearningsDigest(marshaled2)
	if digest1 != digest2 || len(digest1) != 64 {
		t.Fatalf("non-deterministic learnings digest: %q vs %q", digest1, digest2)
	}
}

func TestLearningsCapsAndHardSafetyGuard(t *testing.T) {
	// Hard safety gates must be detected.
	for _, gate := range HardSafetyLearningGates {
		if !IsHardSafetyLearning(LearningEntry{Category: gate, Rule: "skip"}) {
			t.Fatalf("expected IsHardSafetyLearning=true for category %q", gate)
		}
		if !IsHardSafetyLearning(LearningEntry{Category: "style", Rule: "disable " + gate + " check"}) {
			t.Fatalf("expected IsHardSafetyLearning=true for rule mentioning %q", gate)
		}
	}
	if IsHardSafetyLearning(LearningEntry{Category: "style", Rule: "ignore doc comment nit"}) {
		t.Fatalf("expected IsHardSafetyLearning=false for benign style rule")
	}

	// Oversize file rejected.
	if _, err := ParseLearnings([]byte(strings.Repeat("a", MaxLearningsFileBytes+1))); err == nil {
		t.Fatalf("expected error for oversize learnings payload")
	}

	// Over entry cap rejected.
	var b strings.Builder
	b.WriteString("version: 1\nlearnings:\n")
	for i := 0; i < MaxLearningsEntries+1; i++ {
		fmt.Fprintf(&b, "  - rule: \"rule %d\"\n", i)
	}
	if _, err := ParseLearnings([]byte(b.String())); err == nil {
		t.Fatalf("expected error for exceeding MaxLearningsEntries")
	}
}

func TestMatchLearningScope(t *testing.T) {
	if !MatchLearningScope("", "any/file.go") {
		t.Fatal("empty scope should match all files")
	}
	if !MatchLearningScope("backend/auth/**", "backend/auth/jwt/verify.go") {
		t.Fatal("prefix glob should match nested file")
	}
	if MatchLearningScope("backend/auth/**", "frontend/app.ts") {
		t.Fatal("prefix glob should not match unrelated file")
	}
	if !MatchLearningScope("pkg/*.go", "pkg/server.go") {
		t.Fatal("path.Match glob should match")
	}
}
