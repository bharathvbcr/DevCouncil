package dc

import (
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"strings"
	"testing"
)

// validReviewRecord is a record DecodeReviewRecord accepts, for tests to
// mutate one field at a time.
func validReviewRecord() map[string]any {
	return map[string]any{
		"schema":                  2,
		"task_id":                 "TASK-1",
		"acceptance_criterion_id": "AC-1",
		"subject_hash":            "git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
		"harness":                 "manvi 0.4.0",
		"criterion_sha256":        strings.Repeat("d", 64),
		"rubric": map[string]any{
			"path":   "docs/standards/feature-spec.md",
			"sha256": strings.Repeat("a", 64),
		},
		"isolation": map[string]any{"probe": "passed", "detail": "child saw no CLAUDE.md"},
		"reviewers": []any{
			map[string]any{"id": "critic-a", "persona": "design_critic", "model": "m", "status": "completed"},
			map[string]any{"id": "critic-b", "persona": "design_critic", "model": "m", "status": "completed"},
		},
		"findings": []any{
			map[string]any{"id": "F1", "severity": "major", "summary": "unstated retry bound", "resolution": "fixed"},
		},
		"verdict": "passed",
		// A valid-shape signature (64 zero bytes) under a key id. Validate
		// checks only the shape; whether it verifies is VerifySignature's
		// question, tested separately.
		"key_id":    "manvi-prod",
		"signature": base64.StdEncoding.EncodeToString(make([]byte, ed25519.SignatureSize)),
	}
}

func encode(t *testing.T, v any) []byte {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func TestAValidReviewRecordDecodes(t *testing.T) {
	r, err := DecodeReviewRecord(encode(t, validReviewRecord()))
	if err != nil {
		t.Fatal(err)
	}
	if r.CompletedReviewers() != 2 || r.Findings[0].Resolution != ResolutionFixed || r.Isolation.Probe != IsolationPassed || r.Verdict != VerdictPassed {
		t.Errorf("decoded %+v", r)
	}
}

// Every shape the reader would otherwise have to guess at is refused, and the
// refusal names the field.
func TestAMalformedReviewRecordIsRefusedNamingTheField(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(m map[string]any)
		want   string
	}{
		{"legacy schema 1", func(m map[string]any) { m["schema"] = 1 }, "schema 1 is not 2"},
		{"schema 3", func(m map[string]any) { m["schema"] = 3 }, "schema 3 is not 2"},
		{"missing verdict", func(m map[string]any) { delete(m, "verdict") }, "verdict"},
		{"empty verdict", func(m map[string]any) { m["verdict"] = "" }, "verdict"},
		{"unknown verdict", func(m map[string]any) { m["verdict"] = "approved" }, "verdict"},
		{"passed with open blocker", func(m map[string]any) {
			m["verdict"] = "passed"
			m["findings"] = []any{
				map[string]any{"id": "B1", "severity": "blocker", "summary": "missing bounds check", "resolution": "open"},
			}
		}, "verdict is passed"},
		{"unknown field", func(m map[string]any) { m["approved"] = true }, "approved"},
		{"blank task", func(m map[string]any) { m["task_id"] = " " }, "task_id"},
		{"newline in criterion", func(m map[string]any) { m["acceptance_criterion_id"] = "AC\n1" }, "control character"},
		{"subject alphabet", func(m map[string]any) { m["subject_hash"] = "GIT-TREE:AB" }, "subject_hash"},
		{"rubric hash", func(m map[string]any) { m["rubric"].(map[string]any)["sha256"] = "abc" }, "rubric.sha256"},
		{"rubric hash case", func(m map[string]any) { m["rubric"].(map[string]any)["sha256"] = strings.Repeat("A", 64) }, "rubric.sha256"},
		{"no rubric path", func(m map[string]any) { m["rubric"].(map[string]any)["path"] = "" }, "rubric.path"},
		{"probe", func(m map[string]any) { m["isolation"].(map[string]any)["probe"] = "ok" }, "isolation.probe"},
		{"no reviewers", func(m map[string]any) { m["reviewers"] = []any{} }, "0 reviewers"},
		{"duplicate reviewer", func(m map[string]any) {
			m["reviewers"] = []any{
				map[string]any{"id": "a", "persona": "p", "status": "completed"},
				map[string]any{"id": "a", "persona": "p", "status": "completed"},
			}
		}, "twice"},
		{"reviewer status", func(m map[string]any) {
			m["reviewers"].([]any)[0].(map[string]any)["status"] = "done"
		}, "status"},
		{"severity", func(m map[string]any) {
			m["findings"].([]any)[0].(map[string]any)["severity"] = "critical"
		}, "severity"},
		{"resolution", func(m map[string]any) {
			m["findings"].([]any)[0].(map[string]any)["resolution"] = "wontfix"
		}, "resolution"},
		{"contested without note", func(m map[string]any) {
			m["findings"].([]any)[0].(map[string]any)["resolution"] = "contested"
		}, "no note"},
		{"no summary", func(m map[string]any) {
			m["findings"].([]any)[0].(map[string]any)["summary"] = ""
		}, "no summary"},
		{"duplicate finding", func(m map[string]any) {
			f := m["findings"].([]any)[0]
			m["findings"] = []any{f, f}
		}, "finding \"F1\" twice"},
		{"oversized text", func(m map[string]any) {
			m["findings"].([]any)[0].(map[string]any)["summary"] = strings.Repeat("x", 5000)
		}, "over 4096"},
		{"blank key_id", func(m map[string]any) { m["key_id"] = " " }, "key_id"},
		{"no signature", func(m map[string]any) { m["signature"] = "" }, "signature is 0 bytes"},
		{"signature not base64", func(m map[string]any) { m["signature"] = "!!!!" }, "not base64"},
		{"signature wrong length", func(m map[string]any) {
			m["signature"] = base64.StdEncoding.EncodeToString(make([]byte, 10))
		}, "not 64"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			m := validReviewRecord()
			c.mutate(m)
			_, err := DecodeReviewRecord(encode(t, m))
			if err == nil || !strings.Contains(err.Error(), c.want) {
				t.Errorf("err = %v, want one containing %q", err, c.want)
			}
		})
	}
}

func TestTrailingDataAfterARecordIsRefused(t *testing.T) {
	data := append(encode(t, validReviewRecord()), []byte(` {"schema":2}`)...)
	if _, err := DecodeReviewRecord(data); err == nil || !strings.Contains(err.Error(), "trailing") {
		t.Errorf("err = %v", err)
	}
}

func TestAContestedFindingWithANoteDecodes(t *testing.T) {
	m := validReviewRecord()
	f := m["findings"].([]any)[0].(map[string]any)
	f["severity"], f["resolution"], f["note"] = "blocker", "contested", "the bound is in retry.go:40"
	if _, err := DecodeReviewRecord(encode(t, m)); err != nil {
		t.Fatal(err)
	}
}

func TestEnrichedFindingFieldsDecodeAndLegacyFindingsRemainValid(t *testing.T) {
	// Legacy finding without Quote, Persona, Category, Confidence remains valid.
	legacy, err := DecodeReviewRecord(encode(t, validReviewRecord()))
	if err != nil {
		t.Fatalf("legacy record failed to decode: %v", err)
	}
	if legacy.Findings[0].Quote != "" || legacy.Findings[0].Persona != "" || legacy.Findings[0].Category != "" || legacy.Findings[0].Confidence != "" {
		t.Fatalf("expected empty optional fields on legacy finding, got %+v", legacy.Findings[0])
	}

	// Enriched finding with Quote, Persona, Category, and Confidence decodes and preserves all fields.
	m := validReviewRecord()
	f := m["findings"].([]any)[0].(map[string]any)
	f["location"] = "retry.go:40"
	f["quote"] = "\tfor i := 0; ; i++ {"
	f["persona"] = "security-auditor, correctness-reviewer"
	f["category"] = "reliability"
	f["confidence"] = "high"

	enriched, err := DecodeReviewRecord(encode(t, m))
	if err != nil {
		t.Fatalf("enriched record failed to decode: %v", err)
	}
	got := enriched.Findings[0]
	if got.Location != "retry.go:40" || got.Quote != "\tfor i := 0; ; i++ {" ||
		got.Persona != "security-auditor, correctness-reviewer" || got.Category != "reliability" || got.Confidence != "high" {
		t.Fatalf("enriched finding fields not preserved: %+v", got)
	}

	// Unknown fields on finding are still rejected.
	badUnknown := validReviewRecord()
	badUnknown["findings"].([]any)[0].(map[string]any)["extra_field"] = "nope"
	if _, err := DecodeReviewRecord(encode(t, badUnknown)); err == nil || !strings.Contains(err.Error(), "extra_field") {
		t.Fatalf("expected unknown field error, got %v", err)
	}

	// Invalid confidence value is rejected.
	badConf := validReviewRecord()
	badConf["findings"].([]any)[0].(map[string]any)["confidence"] = "certain"
	if _, err := DecodeReviewRecord(encode(t, badConf)); err == nil || !strings.Contains(err.Error(), "confidence") {
		t.Fatalf("expected confidence validation error, got %v", err)
	}

	// Empty severity value is rejected.
	badSev := validReviewRecord()
	badSev["findings"].([]any)[0].(map[string]any)["severity"] = ""
	if _, err := DecodeReviewRecord(encode(t, badSev)); err == nil || !strings.Contains(err.Error(), "severity") {
		t.Fatalf("expected severity validation error, got %v", err)
	}
}

func TestFailedVerdictDecodesWithZeroFindingsOrOpenBlocker(t *testing.T) {
	m := validReviewRecord()
	m["verdict"] = "failed"
	m["findings"] = []any{}
	r, err := DecodeReviewRecord(encode(t, m))
	if err != nil {
		t.Fatalf("failed verdict with zero findings did not decode: %v", err)
	}
	if r.Verdict != VerdictFailed {
		t.Fatalf("verdict = %q, want %q", r.Verdict, VerdictFailed)
	}

	m["findings"] = []any{
		map[string]any{"id": "B1", "severity": "blocker", "summary": "missing bounds check", "resolution": "open"},
	}
	r, err = DecodeReviewRecord(encode(t, m))
	if err != nil {
		t.Fatalf("failed verdict with open blocker did not decode: %v", err)
	}
	if r.Verdict != VerdictFailed {
		t.Fatalf("verdict = %q, want %q", r.Verdict, VerdictFailed)
	}
}

func TestNewReviewRecordSignAndValidateInvariants(t *testing.T) {
	_, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	rubric := ReviewRubric{
		Path:   "docs/standards/feature-spec.md",
		SHA256: strings.Repeat("a", 64),
	}
	isolation := ReviewIsolation{
		Probe:  IsolationPassed,
		Detail: "child saw no CLAUDE.md",
	}
	reviewers := []ReviewerRun{
		{ID: "critic-a", Persona: "design_critic", Model: "m", Status: ReviewerCompleted},
		{ID: "critic-b", Persona: "design_critic", Model: "m", Status: ReviewerCompleted},
	}

	t.Run("passed verdict signs and validates", func(t *testing.T) {
		findings := []ReviewFinding{
			{ID: "F1", Severity: SeverityMajor, Summary: "unstated retry bound", Resolution: ResolutionFixed},
		}
		rec := NewReviewRecord(
			"TASK-1",
			"AC-1",
			"git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			strings.Repeat("d", 64),
			"manvi-serve",
			rubric,
			isolation,
			reviewers,
			findings,
			VerdictPassed,
		)
		if rec.Schema != ReviewRecordSchema {
			t.Fatalf("schema = %d, want %d", rec.Schema, ReviewRecordSchema)
		}
		if rec.Verdict != VerdictPassed {
			t.Fatalf("verdict = %q, want %q", rec.Verdict, VerdictPassed)
		}
		if err := rec.Sign("manvi-prod", priv); err != nil {
			t.Fatalf("Sign: %v", err)
		}
		if err := rec.Validate(); err != nil {
			t.Fatalf("Validate: %v", err)
		}
	})

	t.Run("failed verdict with open blocker signs and validates", func(t *testing.T) {
		findings := []ReviewFinding{
			{ID: "B1", Severity: SeverityBlocker, Summary: "missing bounds check", Resolution: ResolutionOpen},
		}
		rec := NewReviewRecord(
			"TASK-1",
			"AC-1",
			"git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			strings.Repeat("d", 64),
			"manvi-serve",
			rubric,
			isolation,
			reviewers,
			findings,
			VerdictFailed,
		)
		if err := rec.Sign("manvi-prod", priv); err != nil {
			t.Fatalf("Sign: %v", err)
		}
		if err := rec.Validate(); err != nil {
			t.Fatalf("Validate: %v", err)
		}
	})

	t.Run("failed verdict with zero findings signs and validates", func(t *testing.T) {
		rec := NewReviewRecord(
			"TASK-1",
			"AC-1",
			"git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			strings.Repeat("d", 64),
			"manvi-serve",
			rubric,
			isolation,
			reviewers,
			nil,
			VerdictFailed,
		)
		if err := rec.Sign("manvi-prod", priv); err != nil {
			t.Fatalf("Sign: %v", err)
		}
		if err := rec.Validate(); err != nil {
			t.Fatalf("Validate: %v", err)
		}
	})

	t.Run("passed verdict with open blocker is rejected by Validate", func(t *testing.T) {
		findings := []ReviewFinding{
			{ID: "B1", Severity: SeverityBlocker, Summary: "missing bounds check", Resolution: ResolutionOpen},
		}
		rec := NewReviewRecord(
			"TASK-1",
			"AC-1",
			"git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			strings.Repeat("d", 64),
			"manvi-serve",
			rubric,
			isolation,
			reviewers,
			findings,
			VerdictPassed,
		)
		if err := rec.Sign("manvi-prod", priv); err != nil {
			t.Fatalf("Sign: %v", err)
		}
		if err := rec.Validate(); err == nil || !strings.Contains(err.Error(), "verdict is passed") {
			t.Fatalf("Validate err = %v, want open blocker rejection", err)
		}
	})

	t.Run("empty verdict is rejected by Validate", func(t *testing.T) {
		rec := NewReviewRecord(
			"TASK-1",
			"AC-1",
			"git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			strings.Repeat("d", 64),
			"manvi-serve",
			rubric,
			isolation,
			reviewers,
			nil,
			"",
		)
		if err := rec.Sign("manvi-prod", priv); err != nil {
			t.Fatalf("Sign: %v", err)
		}
		if err := rec.Validate(); err == nil || !strings.Contains(err.Error(), "verdict") {
			t.Fatalf("Validate err = %v, want empty verdict rejection", err)
		}
	})
}

func TestFindingSuggestedPatchDecodesAndValidates(t *testing.T) {
	m := validReviewRecord()
	f := m["findings"].([]any)[0].(map[string]any)
	f["suggested_patch"] = "\treturn retry(ctx, 3)\n"
	rec, err := DecodeReviewRecord(encode(t, m))
	if err != nil {
		t.Fatalf("DecodeReviewRecord with suggested_patch: %v", err)
	}
	if rec.Findings[0].SuggestedPatch != "\treturn retry(ctx, 3)\n" {
		t.Fatalf("SuggestedPatch = %q, want %q", rec.Findings[0].SuggestedPatch, "\treturn retry(ctx, 3)\n")
	}

	t.Run("oversized suggested_patch is rejected", func(t *testing.T) {
		m := validReviewRecord()
		m["findings"].([]any)[0].(map[string]any)["suggested_patch"] = strings.Repeat("x", maxReviewText+1)
		if _, err := DecodeReviewRecord(encode(t, m)); err == nil || !strings.Contains(err.Error(), "suggested_patch") || !strings.Contains(err.Error(), "over 4096") {
			t.Fatalf("err = %v, want suggested_patch over 4096", err)
		}
	})

	t.Run("control character in suggested_patch is rejected", func(t *testing.T) {
		m := validReviewRecord()
		m["findings"].([]any)[0].(map[string]any)["suggested_patch"] = "return 1\x00"
		if _, err := DecodeReviewRecord(encode(t, m)); err == nil || !strings.Contains(err.Error(), "suggested_patch") || !strings.Contains(err.Error(), "control character") {
			t.Fatalf("err = %v, want suggested_patch control character", err)
		}
	})
}
