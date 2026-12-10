//go:build !windows

package safefile

import (
	"fmt"
	"io/fs"
	"os"
	"syscall"
)

const noFollowFlags = syscall.O_NOFOLLOW | syscall.O_NONBLOCK | syscall.O_CLOEXEC

func Stat(name string) (fs.FileInfo, error)  { return os.Stat(name) }
func Lstat(name string) (fs.FileInfo, error) { return os.Lstat(name) }

func validateHandle(f *os.File) error {
	_, err := f.Stat()
	return err
}

// LinkCount inspects the open handle, including aliases created after pinning.
func LinkCount(f *os.File) (uint64, error) {
	fi, err := f.Stat()
	if err != nil {
		return 0, err
	}
	info, ok := fi.Sys().(*syscall.Stat_t)
	if !ok {
		return 0, fmt.Errorf("platform cannot count file links")
	}
	//nolint:unconvert // Nlink widths differ between Darwin and Linux.
	return uint64(info.Nlink), nil
}

// IsReparsePointInfo reports whether info describes a Windows reparse point.
// Always false on non-Windows platforms.
func IsReparsePointInfo(info fs.FileInfo) bool { return false }

// IsReparsePoint reports whether path is a Windows reparse point without
// following it. Always false on non-Windows platforms.
func IsReparsePoint(path string) (bool, error) { return false, nil }

// IsReparsePointEntry reports whether a directory entry is a Windows reparse
// point without following it. Always false on non-Windows platforms.
func IsReparsePointEntry(path string, d fs.DirEntry) (bool, error) { return false, nil }

// CheckNoReparsePoints verifies that no existing component from root down to
// target is a Windows reparse point. Always nil on non-Windows platforms.
func CheckNoReparsePoints(root, target string) error { return nil }

// CheckNoNonSymlinkReparsePoints verifies that no existing component from root
// down to target is a non-symlink Windows reparse point (such as a directory
// junction or mount point). Always nil on non-Windows platforms.
func CheckNoNonSymlinkReparsePoints(root, target string) error { return nil }
