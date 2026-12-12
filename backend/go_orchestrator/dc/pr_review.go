package dc

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"strings"
)

// PRReviewRecordSchema is the versioned record layout for pull request reviews.
const PRReviewRecordSchema = 1

// PRReviewTrigger identifies what initiated a pull request review run.
type PRReviewTrigger string

const (
	PRTriggerPullRequest   PRReviewTrigger = "pull_request"
	PRTriggerSlashReview   PRReviewTrigger = "slash_review"
	PRTriggerSlashImprove  PRReviewTrigger = "slash_improve"
	PRTriggerSlashDescribe PRReviewTrigger = "slash_describe"
	PRTriggerSlashAsk      PRReviewTrigger = "slash_ask"
)

// PRBlastSummary captures the DevMap blast-radius metrics included in the review.
type PRBlastSummary struct {
	Available         bool `json:"available"`
	Complete          bool `json:"complete"`
	ChangedFilesCount int  `json:"changed_files_count"`
	SeedsCount        int  `json:"seeds_count"`
	ImpactedCount     int  `json:"impacted_count"`
	AffectedTests     int  `json:"affected_tests"`
}

// PRReviewRecord is a versioned, Ed25519-signed pull request review record
// stored alongside task-scoped ReviewRecord. Unlike ReviewRecord (which binds
// to a TaskID and AcceptanceCriterionID), PRReviewRecord binds to a GitHub
// pull request (Repository, PullNumber, BaseSHA, HeadSHA) and records the real
// persona models executed by the review orchestrator.
type PRReviewRecord struct {
	Schema       int             `json:"schema"`
	Repository   string          `json:"repository"`
	PullNumber   int             `json:"pull_number"`
	BaseSHA      string          `json:"base_sha"`
	HeadSHA      string          `json:"head_sha"`
	Trigger      PRReviewTrigger `json:"trigger"`
	SubjectHash  string          `json:"subject_hash"`
	Harness      string          `json:"harness"`
	BlastSummary PRBlastSummary  `json:"blast_summary"`
	Reviewers    []ReviewerRun   `json:"reviewers"`
	Findings     []ReviewFinding `json:"findings"`
	KeyID        string          `json:"key_id"`
	Signature    string          `json:"signature"`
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
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return PRReviewRecord{}, fmt.Errorf("pr review record: trailing data after the object")
	}
	if err := r.Validate(); err != nil {
		return PRReviewRecord{}, err
	}
	return r, nil
}

// Validate checks every structural invariant of a PRReviewRecord.
func (r PRReviewRecord) Validate() error {
	if r.Schema != PRReviewRecordSchema {
		return fmt.Errorf("pr review record schema %d is not %d", r.Schema, PRReviewRecordSchema)
	}
	if err := validOwnerRepo(r.Repository); err != nil {
		return err
	}
	if r.PullNumber <= 0 {
		return fmt.Errorf("pr review record pull_number %d must be positive", r.PullNumber)
	}
	if !validSHA1(r.BaseSHA) {
		return fmt.Errorf("pr review record base_sha %q is not 40 lowercase hex digits", r.BaseSHA)
	}
	if !validSHA1(r.HeadSHA) {
		return fmt.Errorf("pr review record head_sha %q is not 40 lowercase hex digits", r.HeadSHA)
	}
	switch r.Trigger {
	case PRTriggerPullRequest, PRTriggerSlashReview, PRTriggerSlashImprove, PRTriggerSlashDescribe, PRTriggerSlashAsk:
	default:
		return fmt.Errorf("pr review record trigger %q is not recognized", r.Trigger)
	}
	for _, field := range []struct{ name, value string }{
		{"subject_hash", r.SubjectHash},
		{"harness", r.Harness},
		{"key_id", r.KeyID},
	} {
		if err := checkReviewID(field.name, field.value); err != nil {
			return err
		}
	}
	if !ValidSubjectHash(r.SubjectHash) {
		return fmt.Errorf("pr review record subject_hash %q may hold only a-z, 0-9, ':' and '-'", r.SubjectHash)
	}
	if err := validSignatureShape(r.Signature); err != nil {
		return err
	}
	if r.BlastSummary.ChangedFilesCount < 0 || r.BlastSummary.SeedsCount < 0 || r.BlastSummary.ImpactedCount < 0 || r.BlastSummary.AffectedTests < 0 {
		return fmt.Errorf("pr review record blast_summary counts must be non-negative")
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
		case ReviewerCompleted:
			if strings.TrimSpace(run.Model) == "" {
				return fmt.Errorf("pr review record reviewer %q completed without recording model", run.ID)
			}
		case ReviewerFailed, ReviewerCancelled:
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

// CompletedReviewers counts reviewer runs that completed.
func (r PRReviewRecord) CompletedReviewers() int {
	n := 0
	for _, run := range r.Reviewers {
		if run.Status == ReviewerCompleted {
			n++
		}
	}
	return n
}

func (r PRReviewRecord) signingBytes() ([]byte, error) {
	r.Signature = ""
	return json.Marshal(r)
}

// Sign fills KeyID and computes the Ed25519 signature over the rest of the record.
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

// VerifySignature checks the record's Ed25519 signature against trusted keys.
func (r PRReviewRecord) VerifySignature(trusted ReviewSigners) error {
	if trusted.Count() == 0 {
		return fmt.Errorf("no review signers are configured in %s, so no pr review can be trusted", ReviewSignersRel)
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

func validOwnerRepo(repo string) error {
	if err := checkReviewID("repository", repo); err != nil {
		return err
	}
	owner, name, ok := strings.Cut(repo, "/")
	if !ok || owner == "" || name == "" || strings.Contains(name, "/") {
		return fmt.Errorf("pr review record repository %q must be in owner/repo format", repo)
	}
	return nil
}

func validSHA1(s string) bool {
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
