package dc

import (
	"bytes"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"strings"
	"time"
)

// StubWaiverSchema is the schema version of StubWaiver records stored in
// dcstore's evidence table (type = "stub_waiver").
const StubWaiverSchema = 1

// StubWaiver is a cryptographically signed out-of-band waiver that downgrades a
// specific blocking stub_detected finding to advisory stub_declared.
//
// Inline `allow-stub` comments in source code are author-controlled and have no
// effect on severity. A waiver is honored only when stored in the DevCouncil
// store and signed by a key trusted in `.devcouncil/review_signers.json`
// (ReviewSigners), whose private key lives outside agent-writable repository
// paths.
type StubWaiver struct {
	Schema int    `json:"schema"`
	TaskID string `json:"task_id"`
	Path   string `json:"path"`
	// Line is 1-based. Zero matches any stub finding in Path for TaskID; a
	// positive line number restricts the waiver to that exact line.
	Line      int    `json:"line,omitempty"`
	Reason    string `json:"reason"`
	ExpiresAt string `json:"expires_at,omitempty"`
	KeyID     string `json:"key_id"`
	Signature string `json:"signature"`
}

// Validate checks the structural invariants of a StubWaiver (excluding
// cryptographic verification against ReviewSigners).
func (w StubWaiver) Validate() error {
	if w.Schema != StubWaiverSchema {
		return fmt.Errorf("stub waiver schema is %d, want %d", w.Schema, StubWaiverSchema)
	}
	if err := checkReviewID("task_id", w.TaskID); err != nil {
		return err
	}
	if strings.TrimSpace(w.Path) == "" {
		return fmt.Errorf("stub waiver path must not be empty")
	}
	if w.Line < 0 {
		return fmt.Errorf("stub waiver line must be >= 0, got %d", w.Line)
	}
	if strings.TrimSpace(w.Reason) == "" {
		return fmt.Errorf("stub waiver reason must not be empty")
	}
	if w.ExpiresAt != "" {
		if _, err := time.Parse(time.RFC3339, w.ExpiresAt); err != nil {
			return fmt.Errorf("stub waiver expires_at %q is not RFC3339: %w", w.ExpiresAt, err)
		}
	}
	if err := checkReviewID("key_id", w.KeyID); err != nil {
		return err
	}
	if err := validSignatureShape(w.Signature); err != nil {
		return fmt.Errorf("stub waiver signature: %w", err)
	}
	return nil
}

func (w StubWaiver) signingBytes() ([]byte, error) {
	w.Signature = ""
	return json.Marshal(w)
}

// Sign populates KeyID and Signature using an Ed25519 private key stored
// outside the repository.
func (w *StubWaiver) Sign(keyID string, priv ed25519.PrivateKey) error {
	if len(priv) != ed25519.PrivateKeySize {
		return fmt.Errorf("signing key is %d bytes, not %d", len(priv), ed25519.PrivateKeySize)
	}
	if err := checkReviewID("key_id", keyID); err != nil {
		return err
	}
	if w.Schema == 0 {
		w.Schema = StubWaiverSchema
	}
	w.Path = NormalizePlanPath(w.Path)
	w.KeyID = keyID
	w.Signature = ""
	msg, err := w.signingBytes()
	if err != nil {
		return err
	}
	w.Signature = base64.StdEncoding.EncodeToString(ed25519.Sign(priv, msg))
	return nil
}

// SignersFromMap constructs an in-memory ReviewSigners set from keyID -> public key.
func SignersFromMap(keys map[string]ed25519.PublicKey) (ReviewSigners, error) {
	out := ReviewSigners{keys: make(map[string]ed25519.PublicKey, len(keys))}
	for id, pub := range keys {
		if err := checkReviewID("key_id", id); err != nil {
			return ReviewSigners{}, err
		}
		if len(pub) != ed25519.PublicKeySize {
			return ReviewSigners{}, fmt.Errorf("public key %q is %d bytes, want %d", id, len(pub), ed25519.PublicKeySize)
		}
		out.keys[id] = pub
	}
	return out, nil
}

// VerifySignature checks the waiver's Ed25519 signature against trusted
// ReviewSigners.
func (w StubWaiver) VerifySignature(trusted ReviewSigners) error {
	if trusted.Count() == 0 {
		return fmt.Errorf("no review signers are configured in %s, so no stub waiver can be trusted", ReviewSignersRel)
	}
	pub, ok := trusted.keys[w.KeyID]
	if !ok {
		return fmt.Errorf("the stub waiver is signed by key %q, which %s does not trust", w.KeyID, ReviewSignersRel)
	}
	sig, err := base64.StdEncoding.DecodeString(w.Signature)
	if err != nil || len(sig) != ed25519.SignatureSize {
		return fmt.Errorf("the stub waiver's signature is not a %d-byte ed25519 signature", ed25519.SignatureSize)
	}
	msg, err := w.signingBytes()
	if err != nil {
		return err
	}
	if !ed25519.Verify(pub, msg, sig) {
		return fmt.Errorf("the stub waiver's signature does not verify against key %q", w.KeyID)
	}
	return nil
}

// Expired reports whether the waiver has an ExpiresAt timestamp in the past.
func (w StubWaiver) Expired(now time.Time) bool {
	if w.ExpiresAt == "" {
		return false
	}
	exp, err := time.Parse(time.RFC3339, w.ExpiresAt)
	if err != nil {
		return true
	}
	return !now.Before(exp)
}

// Matches reports whether this waiver applies to a stub finding for (taskID, path, line).
func (w StubWaiver) Matches(taskID, path string, line int, now time.Time) bool {
	if w.TaskID != taskID {
		return false
	}
	if NormalizePlanPath(w.Path) != NormalizePlanPath(path) {
		return false
	}
	if w.Line > 0 && w.Line != line {
		return false
	}
	if w.Expired(now) {
		return false
	}
	return true
}

// DecodeStubWaiver strictly decodes and validates a signed StubWaiver JSON payload.
func DecodeStubWaiver(data []byte) (StubWaiver, error) {
	if len(data) > maxRecordBytes {
		return StubWaiver{}, fmt.Errorf("stub waiver is larger than %d bytes", maxRecordBytes)
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var w StubWaiver
	if err := dec.Decode(&w); err != nil {
		return StubWaiver{}, fmt.Errorf("stub waiver json: %w", err)
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return StubWaiver{}, fmt.Errorf("stub waiver json has trailing data")
	}
	if err := w.Validate(); err != nil {
		return StubWaiver{}, err
	}
	return w, nil
}
