//go:build unix

package dcverify

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// A binary file the secret scan could not read travels in the typed
// `binary_scan_degraded` array, separate from `stub_ast_degraded`, so a binary
// the secret scan skipped is never confused with a stub-check AST fallback.
func TestABinaryTheSecretScanCouldNotReadIsToldApartFromAStubFallback(t *testing.T) {
	root := t.TempDir()
	outside := filepath.Join(t.TempDir(), "target")
	if err := os.WriteFile(outside, []byte("x"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(root, "blob.bin")); err != nil {
		t.Fatal(err)
	}
	c := New(testsupport.DCVerify(t), root)
	c.Timeout = 60 * time.Second
	diff := "diff --git a/blob.bin b/blob.bin\nBinary files a/blob.bin and b/blob.bin differ\n"
	result, err := c.Check(context.Background(), Request{Diff: diff, Planned: []string{"blob.bin"}})
	if err != nil {
		t.Fatalf("check: %v", err)
	}
	if len(result.StubASTDegraded) != 0 {
		t.Fatalf("a skipped binary secret scan was reported as a stub fallback: %q", result.StubASTDegraded)
	}
	if len(result.BinaryScanDegraded) != 1 || result.BinaryScanDegraded[0].Path != "blob.bin" || result.BinaryScanDegraded[0].Reason == "" {
		t.Fatalf("binary_scan_degraded = %+v, want one entry for blob.bin with reason", result.BinaryScanDegraded)
	}
}
