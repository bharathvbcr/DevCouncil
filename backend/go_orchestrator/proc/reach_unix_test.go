//go:build unix

package proc

import (
	"os"
	"testing"
)

// Each question alone: a folder of the user's that is closed to writing can be
// opened by them, and one of somebody else's can be open to all.
func TestFixedForUserAsksWhoOwnsItAndWhetherItCanBeWritten(t *testing.T) {
	own := t.TempDir()
	change(t, os.Chmod(own, 0o555))
	t.Cleanup(func() { change(t, os.Chmod(own, 0o755)) })
	if fixedForUser(own) {
		t.Error("the user's own folder, closed to writing, counts as out of their reach")
	}
	const shared = "/tmp"
	if info, err := os.Stat(shared); err != nil || info.Mode().Perm()&0o002 == 0 {
		t.Skipf("%s is not open to all (%v)", shared, err)
	}
	if fixedForUser(shared) {
		t.Errorf("%s, which everybody can write to, counts as out of the user's reach", shared)
	}
}
