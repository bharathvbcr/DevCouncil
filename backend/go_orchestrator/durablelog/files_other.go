//go:build !unix

package durablelog

import (
	"errors"
	"os"
	"time"
)

// openAppend opens path for appending. There is no O_NOFOLLOW here; the
// caller has already refused a non-regular live file with Lstat.
func openAppend(path string, create bool) (*os.File, error) {
	flags := os.O_WRONLY | os.O_APPEND
	if create {
		flags |= os.O_CREATE
	}
	return os.OpenFile(path, flags, 0o600)
}

// lockFile is best effort off unix: the sidecar is created exclusively and a
// holder older than 30 seconds is treated as dead. Two processes can in
// principle both break a stale lock; the cost is one extra rotation attempt,
// which fails harmlessly because the archive name is checked under the lock.
func lockFile(path string) (func(), error) {
	for i := 0; i < 25; i++ {
		f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
		if err == nil {
			_ = f.Close()
			return func() { _ = os.Remove(path) }, nil
		}
		if !errors.Is(err, os.ErrExist) {
			return nil, err
		}
		if info, serr := os.Lstat(path); serr == nil && time.Since(info.ModTime()) > 30*time.Second {
			_ = os.Remove(path)
			continue
		}
		time.Sleep(40 * time.Millisecond)
	}
	return nil, errors.New("durablelog: rotation lock is held")
}
