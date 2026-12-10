package dc_test

import (
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestStubWaiverSignVerifyAndLoad(t *testing.T) {
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	otherPub, otherPriv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	_ = otherPub

	root := t.TempDir()
	dcDir := filepath.Join(root, ".devcouncil")
	if err := os.MkdirAll(dcDir, 0o755); err != nil {
		t.Fatal(err)
	}
	// Write trusted review signers.
	signersJSON, err := json.Marshal(map[string]any{
		"signers": []map[string]string{
			{"key_id": "maintainer-1", "public_key": base64.StdEncoding.EncodeToString(pub)},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.ReviewSignersRel)), signersJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	trusted, err := dc.LoadReviewSigners(root)
	if err != nil {
		t.Fatalf("LoadReviewSigners: %v", err)
	}

	// Missing waivers file returns empty set (fail closed).
	emptySet, err := dc.LoadStubWaivers(root)
	if err != nil {
		t.Fatalf("LoadStubWaivers missing file: %v", err)
	}
	if emptySet.Authorizes("TASK-1", "src/auth.rs", "stub allowed: later", trusted) {
		t.Fatal("empty waiver set must not authorize anything")
	}

	// Validly signed waiver authorizes matching task, path, and reason.
	w := dc.StubWaiver{
		TaskID: "TASK-1",
		Path:   "src/auth.rs",
		Reason: "deferred to TASK-2",
	}
	if err := w.Sign("maintainer-1", priv); err != nil {
		t.Fatalf("Sign: %v", err)
	}
	waiverJSON, err := json.Marshal(dc.StubWaiverSet{Waivers: []dc.StubWaiver{w}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.StubWaiversRel)), waiverJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	loaded, err := dc.LoadStubWaivers(root)
	if err != nil {
		t.Fatalf("LoadStubWaivers: %v", err)
	}
	msg := "stub allowed: deferred to TASK-2 (was: added code whose body is `todo!()`)"
	if !loaded.Authorizes("TASK-1", "src/auth.rs", msg, trusted) {
		t.Fatal("expected valid signed waiver to authorize matching finding")
	}
	if loaded.Authorizes("TASK-999", "src/auth.rs", msg, trusted) {
		t.Fatal("waiver must not authorize a different task")
	}
	if loaded.Authorizes("TASK-1", "src/other.rs", msg, trusted) {
		t.Fatal("waiver must not authorize a different path")
	}
	if loaded.Authorizes("TASK-1", "src/auth.rs", "stub allowed: something else", trusted) {
		t.Fatal("waiver must not authorize a different reason")
	}

	// Tampered waiver fails verification.
	tampered := w
	tampered.Path = "src/other.rs"
	if tampered.Authorizes("TASK-1", "src/other.rs", msg, trusted) {
		t.Fatal("tampered waiver must fail signature check")
	}

	// Untrusted signer fails verification.
	untrusted := dc.StubWaiver{TaskID: "TASK-1", Path: "src/auth.rs", Reason: "deferred to TASK-2"}
	if err := untrusted.Sign("attacker", otherPriv); err != nil {
		t.Fatal(err)
	}
	if untrusted.Authorizes("TASK-1", "src/auth.rs", msg, trusted) {
		t.Fatal("waiver signed by untrusted key must not authorize")
	}
}
