package dc

import (
	"crypto/ed25519"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// StubWaiversRel is where out-of-band signed stub waivers live, relative to
// the repository root. Like ReviewSignersRel, it sits under `.devcouncil/`,
// which the write gate refuses to let an agent modify, so an agent cannot
// self-authorize inline `allow-stub` comments.
const StubWaiversRel = ".devcouncil/stub_waivers.json"

// StubWaiver is a signed, out-of-band authorization for an intentional stub at
// a specific repository path with a specific declared reason.
type StubWaiver struct {
	TaskID    string `json:"task_id,omitempty"`
	Path      string `json:"path"`
	Reason    string `json:"reason"`
	KeyID     string `json:"key_id"`
	Signature string `json:"signature"`
}

// StubWaiverSet is the collection of signed stub waivers loaded from
// StubWaiversRel.
type StubWaiverSet struct {
	Waivers []StubWaiver `json:"waivers"`
}

// signingBytes is the waiver's bytes to sign and verify, the same scheme as
// ReviewRecord.signingBytes: the waiver with its signature cleared, marshaled
// by encoding/json from the typed struct. The layout is therefore the struct's
// declaration order (task_id, path, reason, key_id, signature), not
// alphabetical, with task_id omitted when empty, "signature":"" present, no
// whitespace, and encoding/json's escaping of <, > and &. Every signature
// already issued covers exactly these bytes, so reordering the fields of
// StubWaiver invalidates them; the on-disk spelling of a waiver (key order,
// whitespace) does not matter, because verification re-marshals it.
func (w StubWaiver) signingBytes() ([]byte, error) {
	w.Signature = ""
	return json.Marshal(w)
}

// Sign fills KeyID and Signature using an ed25519 private key.
func (w *StubWaiver) Sign(keyID string, priv ed25519.PrivateKey) error {
	if len(priv) != ed25519.PrivateKeySize {
		return fmt.Errorf("signing key is %d bytes, not %d", len(priv), ed25519.PrivateKeySize)
	}
	if err := checkReviewID("key_id", keyID); err != nil {
		return err
	}
	if strings.TrimSpace(w.Path) == "" {
		return fmt.Errorf("stub waiver path must not be empty")
	}
	if strings.TrimSpace(w.Reason) == "" {
		return fmt.Errorf("stub waiver reason must not be empty")
	}
	w.KeyID = keyID
	w.Signature = ""
	msg, err := w.signingBytes()
	if err != nil {
		return err
	}
	w.Signature = base64.StdEncoding.EncodeToString(ed25519.Sign(priv, msg))
	return nil
}

// NewStubWaiver is an unsigned waiver for the stubs in path declared with
// reason, for one task or, with an empty taskID, for every task. It refuses
// what could never match a finding, or would not survive the round trip
// through JSON that a signature is checked after. The waiver's reason is reason
// as declaredStubReason gives it, which is how findings report it.
func NewStubWaiver(taskID, path, reason string) (StubWaiver, error) {
	if err := safefile.ValidRepoPath(path); err != nil {
		return StubWaiver{}, fmt.Errorf("stub waiver path %w", err)
	}
	clean := filepath.ToSlash(filepath.Clean(path))
	if clean == "." {
		return StubWaiver{}, fmt.Errorf("stub waiver path %q names the repository, not a file in it", path)
	}
	reason = declaredStubReason(reason)
	if reason == "" {
		return StubWaiver{}, fmt.Errorf("stub waiver reason must not be empty or only comment punctuation")
	}
	for name, value := range map[string]string{"reason": reason, "task_id": taskID} {
		if !utf8.ValidString(value) {
			return StubWaiver{}, fmt.Errorf("stub waiver %s is not valid UTF-8", name)
		}
		if strings.ContainsFunc(value, unicode.IsControl) {
			return StubWaiver{}, fmt.Errorf("stub waiver %s must be one line with no control characters", name)
		}
	}
	return StubWaiver{TaskID: taskID, Path: clean, Reason: reason}, nil
}

// declaredStubReason is reason without the comment punctuation dcverify trims
// from both ends of an allow-stub comment's text (allow_stub_reason_from_rest
// in dc-verify/src/rigor.rs). A finding's message holds only the trimmed text,
// so a waiver signed over the comment as written would never match it.
func declaredStubReason(reason string) string {
	reason = strings.TrimLeft(strings.TrimSpace(reason), ":( \t=")
	return strings.TrimSpace(strings.TrimRight(reason, "*/)>- \t"))
}

// VerifySignature reports whether the waiver is signed by a trusted key in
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

// Authorizes reports whether this waiver is validly signed by trusted and
// matches the finding's task, path, and declared reason.
func (w StubWaiver) Authorizes(taskID, path, message string, trusted ReviewSigners) bool {
	if strings.TrimSpace(w.Path) == "" || strings.TrimSpace(w.Reason) == "" {
		return false
	}
	if w.TaskID != "" && taskID != "" && w.TaskID != taskID {
		return false
	}
	if filepath.ToSlash(filepath.Clean(w.Path)) != filepath.ToSlash(filepath.Clean(path)) {
		return false
	}
	if !strings.Contains(message, w.Reason) {
		return false
	}
	return w.VerifySignature(trusted) == nil
}

// Authorizes reports whether any waiver in the set validly authorizes the
// declared stub finding.
func (s StubWaiverSet) Authorizes(taskID, path, message string, trusted ReviewSigners) bool {
	for _, w := range s.Waivers {
		if w.Authorizes(taskID, path, message, trusted) {
			return true
		}
	}
	return false
}

// LoadStubWaivers reads out-of-band signed stub waivers from StubWaiversRel
// under root. A missing file returns an empty set (fail closed: no inline
// allow-stub comment is waived).
func LoadStubWaivers(root string) (StubWaiverSet, error) {
	path := filepath.Join(root, filepath.FromSlash(StubWaiversRel))
	f, err := os.Open(path)
	if os.IsNotExist(err) {
		return StubWaiverSet{}, nil
	}
	if err != nil {
		return StubWaiverSet{}, fmt.Errorf("opening %s: %w", StubWaiversRel, err)
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil {
		return StubWaiverSet{}, err
	}
	if info.Size() > maxSignersFile {
		return StubWaiverSet{}, fmt.Errorf("%s is larger than %d bytes", StubWaiversRel, maxSignersFile)
	}
	dec := json.NewDecoder(f)
	dec.DisallowUnknownFields()
	var parsed StubWaiverSet
	if err := dec.Decode(&parsed); err != nil {
		return StubWaiverSet{}, fmt.Errorf("%s: %w", StubWaiversRel, err)
	}
	return parsed, nil
}

// AppendStubWaiver adds a signed waiver to StubWaiversRel under root, creating
// the file when it is missing, and reports whether it was not there already.
// The file is one the verifier trusts, so an existing file that does not load
// is refused rather than replaced, and neither it nor its directory may be a
// symlink.
func AppendStubWaiver(root string, w StubWaiver) (added bool, err error) {
	path := filepath.Join(root, filepath.FromSlash(StubWaiversRel))
	dir := filepath.Dir(path)
	if info, err := safefile.Lstat(dir); err == nil && !info.IsDir() {
		return false, fmt.Errorf("%s is not a directory", filepath.Base(dir))
	} else if err != nil && !os.IsNotExist(err) {
		return false, err
	}
	if info, err := safefile.Lstat(path); err == nil && !info.Mode().IsRegular() {
		return false, fmt.Errorf("%s is not a regular file", StubWaiversRel)
	} else if err != nil && !os.IsNotExist(err) {
		return false, err
	}
	set, err := LoadStubWaivers(root)
	if err != nil {
		return false, err
	}
	if slices.Contains(set.Waivers, w) {
		return false, nil
	}
	set.Waivers = append(set.Waivers, w)
	data, err := json.MarshalIndent(set, "", "  ")
	if err != nil {
		return false, err
	}
	data = append(data, '\n')
	if len(data) > maxSignersFile {
		return false, fmt.Errorf("%s would be larger than %d bytes", StubWaiversRel, maxSignersFile)
	}
	if err := safefile.WriteAtomic(path, data, 0o644); err != nil {
		return false, err
	}
	return true, nil
}
