//go:build unix

package proc

import (
	"errors"
	"os"
	"syscall"
)

// fixedForUser reports whether the user can neither change what is at path nor
// allow themselves to: it is somebody else's, and the system refuses to write.
// That asks about groups and access lists too, which the mode does not show.
func fixedForUser(path string) bool {
	info, err := os.Stat(path)
	if err != nil {
		return false
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok || int(stat.Uid) == os.Getuid() || int(stat.Uid) == os.Geteuid() {
		return false
	}
	const write = 2 // W_OK
	err = syscall.Access(path, write)
	return errors.Is(err, syscall.EACCES) || errors.Is(err, syscall.EPERM) || errors.Is(err, syscall.EROFS)
}
