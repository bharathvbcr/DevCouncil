//go:build !windows

package dcgrep

import (
	"os"
	"testing"
)

// makeUnopenable takes every permission from path until the test ends.
func makeUnopenable(t *testing.T, path string) {
	t.Helper()
	if err := os.Chmod(path, 0o000); err != nil {
		t.Fatalf("chmod %s: %v", path, err)
	}
	t.Cleanup(func() { _ = os.Chmod(path, 0o644) })
}
