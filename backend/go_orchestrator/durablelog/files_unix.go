//go:build unix

package durablelog

import (
	"os"
	"syscall"
	"time"
)

// openAppend opens path for appending, refusing a symlink at the final
// component (O_NOFOLLOW) and creating it 0600.
func openAppend(path string, create bool) (*os.File, error) {
	flags := os.O_WRONLY | os.O_APPEND | syscall.O_NOFOLLOW | syscall.O_CLOEXEC
	if create {
		flags |= os.O_CREATE
	}
	return os.OpenFile(path, flags, 0o600)
}

// lockFile takes an exclusive advisory lock on the sidecar at path, retrying
// for about a second. The returned func releases it.
func lockFile(path string) (func(), error) {
	f, err := os.OpenFile(path, os.O_RDWR|os.O_CREATE|syscall.O_NOFOLLOW|syscall.O_CLOEXEC, 0o600)
	if err != nil {
		return nil, err
	}
	var lastErr error
	for i := 0; i < 25; i++ {
		if lastErr = syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); lastErr == nil {
			return func() {
				_ = syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
				_ = f.Close()
			}, nil
		}
		time.Sleep(40 * time.Millisecond)
	}
	_ = f.Close()
	return nil, lastErr
}
