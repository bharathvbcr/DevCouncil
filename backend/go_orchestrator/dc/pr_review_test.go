package dc

import (
	"crypto/ed25519"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func makeValidPRReviewRecord(t *testing.T, keyID string, priv ed25519.PrivateKey) PRReviewRecord {
	t.Helper()
	r := PRReviewRecord{
		Schema:      PRReviewRecordSchema,
		Repository:  "acme/widget",
		PullNumber:  42,
		BaseSHA:     strings.Repeat("a", 40),
		HeadSHA:     strings.Repeat("b", 40),
		Trigger:     PRTriggerPullRequest,
		SubjectHash: "pr-sha256:" + strings.Repeat("c", 64),
		Harness:     "devcouncil-app",
		BlastSummary: PRBlastSummary{
			Available:         true,
			Complete:          true,
			ChangedFilesCount: 3,
			SeedsCount:        2,
			ImpactedCount:     5,
			AffectedTests:     2,
		},
		Reviewers: []ReviewerRun{
			{
				ID:      "persona-security",
				Persona: "security",
				Model:   "anthropic.claude-sonnet-4-20250514-v1:0",
				Status:  ReviewerCompleted,
			},
			{
				ID:      "persona-architecture",
				Persona: "architecture",
				Model:   "anthropic.claude-sonnet-4-20250514-v1:0",
				Status:  ReviewerCompleted,
			},
		},
		Findings: []ReviewFinding{
			{
				ID:         "SEC-1",
				Severity:   SeverityBlocker,
				Summary:    "Unsanitized SQL query interpolation",
				Location:   "pkg/db/query.go:42",
				Resolution: ResolutionOpen,
			},
		},
	}
	if err := r.Sign(keyID, priv); err != nil {
		t.Fatalf("Sign: %v", err)
	}
	return r
}

func TestPRReviewRecordSignVerifyAndDecode(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("GenerateKey: %v", err)
	}
	record := makeValidPRReviewRecord(t, "pr-reviewer-key-1", priv)

	raw, err := json.Marshal(record)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	decoded, err := DecodePRReviewRecord(raw)
	if err != nil {
		t.Fatalf("DecodePRReviewRecord: %v", err)
	}
	if decoded.CompletedReviewers() != 2 {
		t.Fatalf("expected 2 completed reviewers, got %d", decoded.CompletedReviewers())
	}

	// Write trusted signer file and verify signature.
	dir := t.TempDir()
	signerLine, err := PublicSignerLine("pr-reviewer-key-1", priv)
	if err != nil {
		t.Fatalf("PublicSignerLine: %v", err)
	}
	signersPath := filepath.Join(dir, filepath.FromSlash(ReviewSignersRel))
	if err := os.MkdirAll(filepath.Dir(signersPath), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(signersPath, []byte(`{"signers":[`+signerLine+`]}`), 0o644); err != nil {
		t.Fatalf("write signers: %v", err)
	}
	_ = pub
	trusted, err := LoadReviewSigners(dir)
	if err != nil {
		t.Fatalf("LoadReviewSigners: %v", err)
	}
	if err := decoded.VerifySignature(trusted); err != nil {
		t.Fatalf("VerifySignature failed on valid record: %v", err)
	}

	// Tamper with PullNumber -> signature must fail.
	tampered := decoded
	tampered.PullNumber = 43
	if err := tampered.VerifySignature(trusted); err == nil {
		t.Fatal("expected VerifySignature to fail on tampered PullNumber")
	}
}

func TestPRReviewRecordValidationRejectsInvalidInputs(t *testing.T) {
	_, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}

	cases := []struct {
		name   string
		mutate func(*PRReviewRecord)
	}{
		{"wrong schema", func(r *PRReviewRecord) { r.Schema = 99 }},
		{"invalid repository", func(r *PRReviewRecord) { r.Repository = "no-slash" }},
		{"non-positive pull number", func(r *PRReviewRecord) { r.PullNumber = 0 }},
		{"bad base sha", func(r *PRReviewRecord) { r.BaseSHA = "not-a-sha" }},
		{"bad head sha", func(r *PRReviewRecord) { r.HeadSHA = "1234" }},
		{"unknown trigger", func(r *PRReviewRecord) { r.Trigger = "cron" }},
		{"completed reviewer missing model", func(r *PRReviewRecord) { r.Reviewers[0].Model = "" }},
		{"duplicate reviewer id", func(r *PRReviewRecord) { r.Reviewers[1].ID = r.Reviewers[0].ID }},
		{"empty reviewers", func(r *PRReviewRecord) { r.Reviewers = nil }},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rec := makeValidPRReviewRecord(t, "k1", priv)
			tc.mutate(&rec)
			if err := rec.Validate(); err == nil {
				t.Fatalf("expected validation error for %s, got nil", tc.name)
			}
		})
	}
}

func TestDecodePRReviewRecordRejectsUnknownFields(t *testing.T) {
	_, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	rec := makeValidPRReviewRecord(t, "k1", priv)
	raw, err := json.Marshal(rec)
	if err != nil {
		t.Fatal(err)
	}
	// Inject an unknown field.
	injected := strings.TrimSuffix(string(raw), "}") + `,"unknown_extra":true}`
	if _, err := DecodePRReviewRecord([]byte(injected)); err == nil {
		t.Fatal("expected DecodePRReviewRecord to reject unknown fields")
	}

	// Append trailing JSON value.
	trailing := string(raw) + `{}`
	if _, err := DecodePRReviewRecord([]byte(trailing)); err == nil {
		t.Fatal("expected DecodePRReviewRecord to reject trailing JSON data")
	}
}
