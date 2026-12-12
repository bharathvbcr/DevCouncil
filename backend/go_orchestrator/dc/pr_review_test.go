package dc

import (
	"crypto/ed25519"
	"encoding/json"
	"strings"
	"testing"
)

func samplePRReviewRecord() PRReviewRecord {
	return PRReviewRecord{
		Schema:     PRReviewRecordSchema,
		Repository: "acme/widget",
		PullNumber: 42,
		BaseSHA:    strings.Repeat("a", 40),
		HeadSHA:    strings.Repeat("b", 40),
		JobID:      "job-001",
		Lane:       PRReviewLaneBatch,
		BatchJobID: "arn:aws:bedrock:us-east-1:123456789012:model-invocation-job/abc123",
		Harness:    "devcouncil_bedrock_batch",
		Rubric: ReviewRubric{
			Path:   "devcouncil/prreview/default-rubric",
			SHA256: strings.Repeat("c", 64),
		},
		Isolation: ReviewIsolation{
			Probe:  IsolationPassed,
			Detail: "Isolated diff + DevMap context with comment stripping",
		},
		Reviewers: []ReviewerRun{
			{
				ID:      "rev-security",
				Persona: "security_auditor",
				Model:   "anthropic.claude-3-7-sonnet-20250219-v1:0",
				Status:  ReviewerCompleted,
			},
			{
				ID:      "rev-correctness",
				Persona: "correctness_reviewer",
				Model:   "anthropic.claude-3-7-sonnet-20250219-v1:0",
				Status:  ReviewerCompleted,
			},
		},
		Findings: []ReviewFinding{
			{
				ID:         "PR-1",
				Severity:   SeverityMajor,
				Summary:    "Missing bounds check before slice index",
				Location:   "pkg/foo.go:42",
				Resolution: ResolutionOpen,
			},
		},
	}
}

func TestPRReviewRecordSignVerifyAndRoundTrip(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	rec := samplePRReviewRecord()
	if err := rec.Sign("prod-key-1", priv); err != nil {
		t.Fatalf("Sign: %v", err)
	}
	if err := rec.Validate(); err != nil {
		t.Fatalf("Validate: %v", err)
	}
	trusted := NewReviewSigners(map[string]ed25519.PublicKey{"prod-key-1": pub})
	if err := rec.VerifySignature(trusted); err != nil {
		t.Fatalf("VerifySignature: %v", err)
	}

	raw, err := json.Marshal(rec)
	if err != nil {
		t.Fatalf("Marshal: %v", err)
	}
	decoded, err := DecodePRReviewRecord(raw)
	if err != nil {
		t.Fatalf("DecodePRReviewRecord: %v", err)
	}
	if err := decoded.VerifySignature(trusted); err != nil {
		t.Fatalf("decoded VerifySignature: %v", err)
	}
	if decoded.CompletedReviewers() != 2 {
		t.Fatalf("expected 2 completed reviewers, got %d", decoded.CompletedReviewers())
	}

	// Tampering after signing must fail verification.
	decoded.HeadSHA = strings.Repeat("f", 40)
	if err := decoded.VerifySignature(trusted); err == nil {
		t.Fatal("expected VerifySignature to reject tampered HeadSHA")
	}
}

func TestPRReviewRecordRejectsInvalidFields(t *testing.T) {
	_, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}

	cases := []struct {
		name   string
		mutate func(*PRReviewRecord)
	}{
		{"bad_schema", func(r *PRReviewRecord) { r.Schema = 99 }},
		{"bad_repo", func(r *PRReviewRecord) { r.Repository = "not-a-repo" }},
		{"zero_pr", func(r *PRReviewRecord) { r.PullNumber = 0 }},
		{"bad_base_sha", func(r *PRReviewRecord) { r.BaseSHA = "short" }},
		{"bad_head_sha", func(r *PRReviewRecord) { r.HeadSHA = strings.Repeat("Z", 40) }},
		{"bad_lane", func(r *PRReviewRecord) { r.Lane = "unknown" }},
		{"no_reviewers", func(r *PRReviewRecord) { r.Reviewers = nil }},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rec := samplePRReviewRecord()
			tc.mutate(&rec)
			_ = rec.Sign("k1", priv)
			if err := rec.Validate(); err == nil {
				t.Fatalf("expected validation error for %s", tc.name)
			}
		})
	}
}

func TestDecodePRReviewRecordRejectsUnknownFields(t *testing.T) {
	_, priv, _ := ed25519.GenerateKey(nil)
	rec := samplePRReviewRecord()
	_ = rec.Sign("k1", priv)
	raw, _ := json.Marshal(rec)
	withExtra := strings.TrimSuffix(string(raw), "}") + `,"extra":"nope"}`
	if _, err := DecodePRReviewRecord([]byte(withExtra)); err == nil {
		t.Fatal("expected DecodePRReviewRecord to reject unknown fields")
	}
}
