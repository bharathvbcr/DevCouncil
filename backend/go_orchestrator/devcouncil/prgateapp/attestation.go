package prgateapp

import (
	"crypto/ed25519"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	jsonv2 "encoding/json/v2"
	"errors"
	"fmt"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// PRReviewAttestationSchema matches Manvi's serve.PRReviewAttestationSchema.
	PRReviewAttestationSchema = "manvi.pr_review_attestation/v1"
	// EphemeralSigningKeyID is reserved by Manvi for ephemeral keys and MUST
	// always be rejected fail-closed by devcouncil-app.
	EphemeralSigningKeyID = "manvi-pr-review-ephemeral"
)

// ParsePinnedEd25519PublicKey parses either a raw base64-encoded 32-byte
// Ed25519 public key or a JSON object `{"key_id":"...","public_key":"<base64>"}`.
// Rejects all-zero keys and malformed encodings fail-closed.
func ParsePinnedEd25519PublicKey(raw string) (ed25519.PublicKey, string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return nil, "", errors.New("pinned Ed25519 public key is empty")
	}
	var keyID string
	b64 := trimmed
	if strings.HasPrefix(trimmed, "{") {
		var parsed struct {
			KeyID     string `json:"key_id"`
			PublicKey string `json:"public_key"`
		}
		if err := jsonv2.Unmarshal([]byte(trimmed), &parsed); err != nil {
			return nil, "", fmt.Errorf("decode pinned Ed25519 public key JSON: %w", err)
		}
		keyID = strings.TrimSpace(parsed.KeyID)
		b64 = strings.TrimSpace(parsed.PublicKey)
		if keyID == EphemeralSigningKeyID {
			return nil, "", fmt.Errorf("refusing ephemeral key_id %q as pinned trust anchor", keyID)
		}
	}
	decoded, err := base64.StdEncoding.DecodeString(b64)
	if err != nil {
		return nil, "", fmt.Errorf("pinned Ed25519 public key is not base64: %w", err)
	}
	if len(decoded) != ed25519.PublicKeySize {
		return nil, "", fmt.Errorf("pinned Ed25519 public key is %d bytes, want %d", len(decoded), ed25519.PublicKeySize)
	}
	if isAllZeroKey(decoded) {
		return nil, "", errors.New("pinned Ed25519 public key is all zero")
	}
	return ed25519.PublicKey(decoded), keyID, nil
}

func isAllZeroKey(b []byte) bool {
	for _, c := range b {
		if c != 0 {
			return false
		}
	}
	return true
}

// prGateReportDigest computes the SHA-256 of a prgate.Report's canonical
// deterministic JSON encoding, matching Manvi/manvi/serve/pr_review_attest.go.
func prGateReportDigest(r prgate.Report) (string, error) {
	raw, err := jsonv2.Marshal(r, jsonv2.Deterministic(true))
	if err != nil {
		return "", fmt.Errorf("encode pr_gate report: %w", err)
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:]), nil
}

// attestationSigningBytes returns the canonical deterministic JSON bytes
// covered by PRReviewAttestation.Signature, matching Manvi's
// attestationSigningBytes in manvi/serve/pr_review_attest.go.
func attestationSigningBytes(a PRReviewAttestation) ([]byte, error) {
	a.Signature = ""
	return jsonv2.Marshal(a, jsonv2.Deterministic(true))
}

// VerifyPRReviewAttestation mirrors Manvi/manvi/serve/pr_review_attest.go:L86-L125
// and additionally rejects ephemeral signing keys (`manvi-pr-review-ephemeral`).
func VerifyPRReviewAttestation(a PRReviewAttestation, recordSignature string, gate prgate.Report, pub ed25519.PublicKey) error {
	if a.Schema != PRReviewAttestationSchema {
		return fmt.Errorf("attestation schema %q is not %q", a.Schema, PRReviewAttestationSchema)
	}
	if len(pub) != ed25519.PublicKeySize || isAllZeroKey(pub) {
		return errors.New("no valid pinned ed25519 public key to verify the attestation with")
	}
	if strings.TrimSpace(a.KeyID) == "" || strings.TrimSpace(a.KeyID) == EphemeralSigningKeyID {
		return fmt.Errorf("refusing attestation signed with untrusted key_id %q", a.KeyID)
	}
	if a.RecordSignature == "" || a.RecordSignature != recordSignature {
		return errors.New("the attestation speaks for a different review record")
	}
	digest, err := prGateReportDigest(gate)
	if err != nil {
		return err
	}
	if digest != a.PRGateSHA256 || gate.Outcome != a.PRGateOutcome {
		return errors.New("the pr_gate report is not the one the attestation was signed over")
	}
	sig, err := base64.StdEncoding.DecodeString(a.Signature)
	if err != nil || len(sig) != ed25519.SignatureSize {
		return errors.New("the attestation signature is not an ed25519 signature")
	}
	msg, err := attestationSigningBytes(a)
	if err != nil {
		return err
	}
	if !ed25519.Verify(pub, msg, sig) {
		return errors.New("the attestation signature does not verify")
	}
	return nil
}

// VerifyPRReviewResult verifies both dc.ReviewRecord and PRReviewAttestation
// fail-closed against the operator-pinned Ed25519 public key before any review
// summary or inline comment may be published to GitHub.
func VerifyPRReviewResult(res PRReviewResult, expectedBaseSHA, expectedHeadSHA string, pinnedPub ed25519.PublicKey, pinnedKeyID string) error {
	if len(pinnedPub) != ed25519.PublicKeySize || isAllZeroKey(pinnedPub) {
		return errors.New("pinned Ed25519 public key is not configured")
	}
	if res.Attestation == nil {
		return errors.New("PRReviewResult is missing attestation")
	}
	if res.PRGate == nil {
		return errors.New("PRReviewResult is missing pr_gate report")
	}
	if res.Verdict == nil {
		return errors.New("PRReviewResult is missing verdict")
	}

	// Reject ephemeral keys in either the record or the attestation.
	recKeyID := strings.TrimSpace(res.ReviewRecord.KeyID)
	attKeyID := strings.TrimSpace(res.Attestation.KeyID)
	if recKeyID == "" || recKeyID == EphemeralSigningKeyID {
		return fmt.Errorf("refusing review record signed with untrusted key_id %q", recKeyID)
	}
	if attKeyID == "" || attKeyID == EphemeralSigningKeyID {
		return fmt.Errorf("refusing attestation signed with untrusted key_id %q", attKeyID)
	}
	if recKeyID != attKeyID {
		return fmt.Errorf("key_id mismatch between review record (%q) and attestation (%q)", recKeyID, attKeyID)
	}
	if wantID := strings.TrimSpace(pinnedKeyID); wantID != "" && recKeyID != wantID {
		return fmt.Errorf("review key_id %q does not match pinned key_id %q", recKeyID, wantID)
	}

	// Verify dc.ReviewRecord schema, invariants, and Ed25519 signature.
	if err := res.ReviewRecord.Validate(); err != nil {
		return fmt.Errorf("invalid review record: %w", err)
	}
	if err := res.ReviewRecord.VerifySignatureWithKey(pinnedPub); err != nil {
		return fmt.Errorf("verify review record signature: %w", err)
	}

	// Verify PRReviewAttestation against pinned key, record signature, and pr_gate report.
	if err := VerifyPRReviewAttestation(*res.Attestation, res.ReviewRecord.Signature, *res.PRGate, pinnedPub); err != nil {
		return fmt.Errorf("verify review attestation: %w", err)
	}

	// Bind attested SHAs and Verdict to the outer PRReviewResult and PR job.
	if expectedBaseSHA != "" && !strings.EqualFold(res.Attestation.BaseSHA, expectedBaseSHA) {
		return fmt.Errorf("attested base_sha %q does not match expected %q", res.Attestation.BaseSHA, expectedBaseSHA)
	}
	if expectedHeadSHA != "" {
		if !strings.EqualFold(res.Attestation.HeadSHA, expectedHeadSHA) {
			return fmt.Errorf("attested head_sha %q does not match expected %q", res.Attestation.HeadSHA, expectedHeadSHA)
		}
		if !strings.EqualFold(res.ReviewedHeadSHA, expectedHeadSHA) {
			return fmt.Errorf("reviewed_head_sha %q does not match expected %q", res.ReviewedHeadSHA, expectedHeadSHA)
		}
	}
	if res.Verdict.Recommendation != res.Attestation.Verdict.Recommendation ||
		!slices.Equal(res.Verdict.DecidedBy, res.Attestation.Verdict.DecidedBy) {
		return errors.New("PRReviewResult.Verdict does not match signed attestation verdict")
	}

	return nil
}
