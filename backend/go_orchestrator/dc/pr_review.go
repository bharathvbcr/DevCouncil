package dc

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"strings"
)

// PRReviewRecordSchema is the pull-request review record layout version.
const PRReviewRecordSchema = 1

// PRReviewLane classifies how a pull-request review was executed.
type PRReviewLane string

const (
	// PRReviewLaneBatch runs asynchronously via AWS Bedrock Batch Inference.
	PRReviewLaneBatch PRReviewLane = "batch"
	// PRReviewLaneFlex runs immediately via AWS Bedrock Flex/on-demand inference
	// for interactive slash commands.
	PRReviewLaneFlex PRReviewLane = "flex"
)

// PRReviewRecord is an Ed25519-signed pull-request review artifact persisted
// by the hosted DevCouncil review service. It complements task-scoped
// ReviewRecord by anchoring multi-persona findings to a GitHub repository,
// pull request number, base/head commit SHAs, and execution lane.
type PRReviewRecord struct {
	Schema     int             `json:"schema"`
	Repository string          `json:"repository"`
	PullNumber int             `json:"pull_number"`
	BaseSHA    string          `json:"base_sha"`
	HeadSHA    string          `json:"head_sha"`
	JobID      string          `json:"job_id"`
	Lane       PRReviewLane    `json:"lane"`
	BatchJobID string          `json:"batch_job_id,omitempty"`
	Harness    string          `json:"harness"`
	Rubric     ReviewRubric    `json:"rubric"`
	Isolation  ReviewIsolation `json:"isolation"`
	Reviewers  []ReviewerRun   `json:"reviewers"`
	Findings   []ReviewFinding `json:"findings"`
	// KeyID and Signature are the last fields and Signature is cleared before
	// computing signingBytes, matching ReviewRecord's signing contract.
	KeyID     string `json:"key_id"`
	Signature string `json:"signature"`
}

// NewReviewSigners constructs a trusted ReviewSigners set from in-memory
// public keys (useful for service configuration and verification tests).
func NewReviewSigners(keys map[string]ed25519.PublicKey) ReviewSigners {
	copied := make(map[string]ed25519.PublicKey, len(keys))
	for id, pub := range keys {
		if len(pub) == ed25519.PublicKeySize && !allZero(pub) {
			cp := make(ed25519.PublicKey, ed25519.PublicKeySize)
			copy(cp, pub)
			copied[id] = cp
		}
	}
	return ReviewSigners{keys: copied}
}

// DecodePRReviewRecord decodes and validates a PRReviewRecord, refusing
// unknown fields and trailing data.
func DecodePRReviewRecord(data []byte) (PRReviewRecord, error) {
	if len(data) > maxRecordBytes {
		return PRReviewRecord{}, fmt.Errorf("pr review record is over %d bytes", maxRecordBytes)
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var r PRReviewRecord
	if err := dec.Decode(&r); err != nil {
		return PRReviewRecord{}, fmt.Errorf("pr review record: %w", err)
	}
	if dec.More() {
		return PRReviewRecord{}, fmt.Errorf("pr review record: trailing data after the object")
	}
	if err := r.Validate(); err != nil {
		return PRReviewRecord{}, err
	}
	return r, nil
}

// Validate checks the structural invariants of a PRReviewRecord.
func (r PRReviewRecord) Validate() error {
	if r.Schema != PRReviewRecordSchema {
		return fmt.Errorf("pr review record schema %d is not %d", r.Schema, PRReviewRecordSchema)
	}
	if !validOwnerRepo(r.Repository) {
		return fmt.Errorf("pr review record repository %q must be owner/repo", r.Repository)
	}
	if r.PullNumber <= 0 {
		return fmt.Errorf("pr review record pull_number %d must be > 0", r.PullNumber)
	}
	if !validGitSHA40(r.BaseSHA) {
		return fmt.Errorf("pr review record base_sha %q is not a 40-char lowercase hex SHA", r.BaseSHA)
	}
	if !validGitSHA40(r.HeadSHA) {
		return fmt.Errorf("pr review record head_sha %q is not a 40-char lowercase hex SHA", r.HeadSHA)
	}
	for _, field := range []struct{ name, value string }{
		{"job_id", r.JobID},
		{"harness", r.Harness},
		{"rubric.path", r.Rubric.Path},
		{"key_id", r.KeyID},
	} {
		if err := checkReviewID(field.name, field.value); err != nil {
			return err
		}
	}
	switch r.Lane {
	case PRReviewLaneBatch, PRReviewLaneFlex:
	default:
		return fmt.Errorf("pr review record lane %q is not batch or flex", r.Lane)
	}
	if r.BatchJobID != "" {
		if err := checkReviewID("batch_job_id", r.BatchJobID); err != nil {
			return err
		}
	}
	if err := validSignatureShape(r.Signature); err != nil {
		return err
	}
	if !validSHA256(r.Rubric.SHA256) {
		return fmt.Errorf("pr review record rubric.sha256 %q is not 64 lowercase hex digits", r.Rubric.SHA256)
	}
	switch r.Isolation.Probe {
	case IsolationPassed, IsolationFailed, IsolationNotRun:
	default:
		return fmt.Errorf("pr review record isolation.probe %q is not passed, failed or not_run", r.Isolation.Probe)
	}
	if err := checkReviewText("isolation.detail", r.Isolation.Detail); err != nil {
		return err
	}
	if len(r.Reviewers) == 0 || len(r.Reviewers) > maxReviewers {
		return fmt.Errorf("pr review record lists %d reviewers (want 1-%d)", len(r.Reviewers), maxReviewers)
	}
	seen := make(map[string]bool, len(r.Reviewers))
	for i, run := range r.Reviewers {
		if err := checkReviewID(fmt.Sprintf("reviewers[%d].id", i), run.ID); err != nil {
			return err
		}
		if seen[run.ID] {
			return fmt.Errorf("pr review record lists reviewer %q twice: independent runs need distinct ids", run.ID)
		}
		seen[run.ID] = true
		if err := checkReviewID(fmt.Sprintf("reviewers[%d].persona", i), run.Persona); err != nil {
			return err
		}
		if err := checkReviewText(fmt.Sprintf("reviewers[%d].model", i), run.Model); err != nil {
			return err
		}
		if err := checkReviewText(fmt.Sprintf("reviewers[%d].error", i), run.Error); err != nil {
			return err
		}
		switch run.Status {
		case ReviewerCompleted, ReviewerFailed, ReviewerCancelled:
		default:
			return fmt.Errorf("pr review record reviewer %q has status %q (want completed, failed or cancelled)", run.ID, run.Status)
		}
	}
	if len(r.Findings) > maxFindings {
		return fmt.Errorf("pr review record lists %d findings (at most %d)", len(r.Findings), maxFindings)
	}
	findingIDs := make(map[string]bool, len(r.Findings))
	for i, f := range r.Findings {
		if err := checkReviewID(fmt.Sprintf("findings[%d].id", i), f.ID); err != nil {
			return err
		}
		if findingIDs[f.ID] {
			return fmt.Errorf("pr review record lists finding %q twice", f.ID)
		}
		findingIDs[f.ID] = true
		switch f.Severity {
		case SeverityBlocker, SeverityMajor, SeverityNit:
		default:
			return fmt.Errorf("pr review record finding %q has severity %q (want blocker, major or nit)", f.ID, f.Severity)
		}
		switch f.Resolution {
		case ResolutionOpen, ResolutionFixed:
		case ResolutionContested:
			if strings.TrimSpace(f.Note) == "" {
				return fmt.Errorf("pr review record finding %q is contested with no note saying why", f.ID)
			}
		default:
			return fmt.Errorf("pr review record finding %q has resolution %q (want open, fixed or contested)", f.ID, f.Resolution)
		}
		if strings.TrimSpace(f.Summary) == "" {
			return fmt.Errorf("pr review record finding %q has no summary", f.ID)
		}
		for name, text := range map[string]string{"summary": f.Summary, "location": f.Location, "note": f.Note} {
			if err := checkReviewText(fmt.Sprintf("findings[%d].%s", i, name), text); err != nil {
				return err
			}
		}
	}
	return nil
}

func (r PRReviewRecord) signingBytes() ([]byte, error) {
	r.Signature = ""
	return json.Marshal(r)
}

// Sign fills KeyID and computes the Ed25519 signature over the PRReviewRecord.
func (r *PRReviewRecord) Sign(keyID string, priv ed25519.PrivateKey) error {
	if len(priv) != ed25519.PrivateKeySize {
		return fmt.Errorf("signing key is %d bytes, not %d", len(priv), ed25519.PrivateKeySize)
	}
	if err := checkReviewID("key_id", keyID); err != nil {
		return err
	}
	r.KeyID = keyID
	r.Signature = ""
	msg, err := r.signingBytes()
	if err != nil {
		return err
	}
	r.Signature = base64.StdEncoding.EncodeToString(ed25519.Sign(priv, msg))
	return nil
}

// VerifySignature checks the PRReviewRecord's Ed25519 signature against trusted.
func (r PRReviewRecord) VerifySignature(trusted ReviewSigners) error {
	if trusted.Count() == 0 {
		return fmt.Errorf("no review signers are configured in %s, so no review can be trusted", ReviewSignersRel)
	}
	pub, ok := trusted.keys[r.KeyID]
	if !ok {
		return fmt.Errorf("the pr review is signed by key %q, which %s does not trust", r.KeyID, ReviewSignersRel)
	}
	sig, err := base64.StdEncoding.DecodeString(r.Signature)
	if err != nil || len(sig) != ed25519.SignatureSize {
		return fmt.Errorf("the pr review's signature is not a %d-byte ed25519 signature", ed25519.SignatureSize)
	}
	msg, err := r.signingBytes()
	if err != nil {
		return err
	}
	if !ed25519.Verify(pub, msg, sig) {
		return fmt.Errorf("the pr review's signature does not verify against key %q: its bytes were changed after it was signed", r.KeyID)
	}
	return nil
}

// CompletedReviewers counts how many reviewer runs completed.
func (r PRReviewRecord) CompletedReviewers() int {
	n := 0
	for _, run := range r.Reviewers {
		if run.Status == ReviewerCompleted {
			n++
		}
	}
	return n
}

func validOwnerRepo(s string) bool {
	if err := checkReviewID("repository", s); err != nil {
		return false
	}
	owner, repo, ok := strings.Cut(s, "/")
	if !ok || owner == "" || repo == "" || strings.Contains(repo, "/") {
		return false
	}
	return true
}

func validGitSHA40(s string) bool {
	if len(s) != 40 {
		return false
	}
	for _, c := range s {
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'f') {
			return false
		}
	}
	return true
}
