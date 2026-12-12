package prreview

import (
	"context"
	"crypto/ed25519"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
)

const sampleDiff = `diff --git a/pkg/handler.go b/pkg/handler.go
--- a/pkg/handler.go
+++ b/pkg/handler.go
@@ -10,3 +10,5 @@ func Handle(arr []string, i int) string {
 	if arr == nil {
 		return ""
 	}
+	val := arr[i]
+	return val
 }
`

func TestRenderScrubbedMapsDiffHunksSuggestionsAndRedactsSecrets(t *testing.T) {
	outcome := &modelrouter.ReviewOutcome{
		Lane:       dc.PRReviewLaneBatch,
		BatchJobID: "batch-job-99",
		Summary:    "Reviewed handler with token ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD",
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security_auditor", Model: "claude", Status: dc.ReviewerCompleted},
			{ID: "r2", Persona: "correctness_reviewer", Model: "claude", Status: dc.ReviewerCompleted},
		},
		Findings: []modelrouter.PersonaFinding{
			{
				Persona:    "correctness_reviewer",
				Severity:   dc.SeverityBlocker,
				Path:       "pkg/handler.go",
				Line:       13,
				EndLine:    14,
				Title:      "Unchecked slice index",
				Body:       "Bounds check i before indexing arr.",
				Suggestion: "if i < 0 || i >= len(arr) {\n\treturn \"\"\n}\nval := arr[i]\nreturn val",
			},
			{
				Persona:  "security_auditor",
				Severity: dc.SeverityMajor,
				Path:     "pkg/handler.go",
				Line:     999, // outside hunk -> must roll into top-level summary
				Title:    "File-level audit note",
				Body:     "Ensure caller validates auth header.",
			},
		},
	}

	rev, err := RenderScrubbed(context.Background(), RenderInput{
		Repository: "acme/widget",
		PullNumber: 12,
		BaseSHA:    strings.Repeat("1", 40),
		HeadSHA:    strings.Repeat("2", 40),
		Diff:       sampleDiff,
		Outcome:    outcome,
	}, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed: %v", err)
	}

	if rev.Event != "REQUEST_CHANGES" {
		t.Fatalf("expected REQUEST_CHANGES on blocker finding, got %q", rev.Event)
	}
	if len(rev.InlineComments) != 1 {
		t.Fatalf("expected 1 inline comment mapped to diff hunk, got %d", len(rev.InlineComments))
	}
	ic := rev.InlineComments[0]
	if ic.Path != "pkg/handler.go" || ic.StartLine != 13 || ic.Line != 14 || ic.Side != "RIGHT" {
		t.Fatalf("unexpected inline comment anchor: %+v", ic)
	}
	if !strings.Contains(ic.Body, "```suggestion\n") {
		t.Fatalf("expected GitHub suggestion block in inline comment: %s", ic.Body)
	}
	if rev.UnmappedCount != 1 || !strings.Contains(rev.Body, "File-level audit note") {
		t.Fatalf("expected out-of-hunk finding rolled into summary body: %s", rev.Body)
	}
	if strings.Contains(rev.Body, "ghp_1234567890") {
		t.Fatalf("secret was not redacted by scrubber: %s", rev.Body)
	}
}

func TestRenderScrubbedFailsClosedWhenRequiredBinaryMissing(t *testing.T) {
	scrubber := &redact.Scrubber{RequireBinary: true}
	_, err := RenderScrubbed(context.Background(), RenderInput{
		Repository: "acme/widget",
		PullNumber: 12,
		BaseSHA:    strings.Repeat("1", 40),
		HeadSHA:    strings.Repeat("2", 40),
		Diff:       sampleDiff,
		Outcome: &modelrouter.ReviewOutcome{
			Lane:    dc.PRReviewLaneFlex,
			Summary: "ok",
		},
	}, scrubber)
	if err == nil {
		t.Fatal("expected fail-closed error when scrubber binary is required but missing")
	}
}

func TestBuildSignedPRReviewRecord(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	rec, err := BuildSignedPRReviewRecord(
		"job-42",
		"acme/widget",
		42,
		strings.Repeat("a", 40),
		strings.Repeat("b", 40),
		&modelrouter.ReviewOutcome{
			Lane:       dc.PRReviewLaneBatch,
			BatchJobID: "batch-42",
			Reviewers: []dc.ReviewerRun{
				{ID: "r1", Persona: "security_auditor", Model: "claude", Status: dc.ReviewerCompleted},
			},
			Findings: []modelrouter.PersonaFinding{
				{Persona: "security_auditor", Severity: dc.SeverityMajor, Path: "pkg/handler.go", Line: 13, Title: "Bounds check", Body: "Add check"},
			},
		},
		"review-key-1",
		priv,
	)
	if err != nil {
		t.Fatalf("BuildSignedPRReviewRecord: %v", err)
	}
	trusted := dc.NewReviewSigners(map[string]ed25519.PublicKey{"review-key-1": pub})
	if err := rec.VerifySignature(trusted); err != nil {
		t.Fatalf("VerifySignature: %v", err)
	}
}
