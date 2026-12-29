package testsupport

import (
	"os"
	"path/filepath"
	"runtime"
	"syscall"
	"testing"
)

// asAnotherUser runs f with the file access of a user who owns nothing here. Only
// root can take another user's place; it is also the one user for whom taking the
// write permission away changes nothing.
func asAnotherUser(t *testing.T, f func()) {
	t.Helper()
	const nobody = 65534
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()
	setFSUID := func(id uintptr) uintptr {
		previous, _, _ := syscall.RawSyscall(syscall.SYS_SETFSUID, id, 0, 0)
		return previous
	}
	setFSUID(nobody)
	// The call reports no errors. A second one names the user in effect.
	now := setFSUID(nobody)
	defer setFSUID(uintptr(os.Geteuid()))
	if now != nobody {
		t.Fatalf("file access is still user %d's", now)
	}
	f()
}

// TestACopyThatIsAlreadyThereNeedsNoWriteAccess covers two users of one temp
// directory, and a read-only target. Asking for a copy that was there already
// failed on the lock file, or on marking the copy as used.
func TestACopyThatIsAlreadyThereNeedsNoWriteAccess(t *testing.T) {
	dir := t.TempDir()
	// Another user must be able to reach the copies.
	for _, d := range []string{dir, filepath.Dir(dir)} {
		if err := os.Chmod(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if os.Geteuid() == 0 {
		var err error
		asAnotherUser(t, func() { _, err = os.Stat(dir) })
		if err != nil {
			// TMPDIR is inside a private directory. /tmp is open to every user.
			if dir, err = os.MkdirTemp("/tmp", "devcouncil-otheruser-"); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			if err := os.Chmod(dir, 0o755); err != nil {
				t.Fatal(err)
			}
		}
	}
	parent := filepath.Join(dir, "devcouncil-stable")
	data := []byte("a build both users have")
	want, err := publishInto(parent, "devmap", data)
	if err != nil {
		t.Fatalf("publishInto: %v", err)
	}
	lock := filepath.Join(parent, publishLockName)

	check := func(t *testing.T) {
		t.Helper()
		if got, err := publishInto(parent, "devmap", data); err != nil || got != want {
			t.Errorf("a copy that is already there = %q, %v; want %q", got, err, want)
		}
		if !reuseCopy(want) {
			t.Error("a copy this process was handed earlier was reported gone")
		}
		if got, err := publishInto(parent, "devmap", []byte("a build only one has")); err == nil {
			t.Errorf("publishInto returned %q, which it could not write", got)
		}
		if err := os.Truncate(want, 1); err == nil {
			t.Fatal("the copy could be changed, so this test shows nothing")
		}
	}

	if os.Geteuid() != 0 {
		// The owner without write permission. The mark needs none from an owner.
		for path, mode := range map[string]os.FileMode{lock: 0, want: 0o555, parent: 0o555} {
			if err := os.Chmod(path, mode); err != nil {
				t.Fatal(err)
			}
		}
		t.Cleanup(func() { _ = os.Chmod(parent, 0o755) })
		check(t)
		return
	}
	t.Run("the lock", func(t *testing.T) { asAnotherUser(t, func() { check(t) }) })
	if err := os.Chmod(lock, 0o666); err != nil {
		t.Fatal(err)
	}
	t.Run("the mark", func(t *testing.T) { asAnotherUser(t, func() { check(t) }) })
}
