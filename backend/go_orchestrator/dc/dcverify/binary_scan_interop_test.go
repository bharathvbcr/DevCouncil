//go:build unix

package dcverify

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// A binary the secret scan could not read is reported in BinaryScanDegraded
// rather than StubASTDegraded, so it is never confused with a stub fallback.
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
	if len(result.BinaryScanDegraded) != 1 || !strings.HasPrefix(result.BinaryScanDegraded[0], "blob.bin: binary file not read: ") {
		t.Fatalf("binary secret-scan degradations = %q, want one entry for blob.bin", result.BinaryScanDegraded)
	}
}
