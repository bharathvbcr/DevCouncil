//go:build !windows

package safefile

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"syscall"
)

const noFollowFlags = syscall.O_NOFOLLOW | syscall.O_NONBLOCK | syscall.O_CLOEXEC

func Stat(name string) (fs.FileInfo, error)  { return os.Stat(name) }
func Lstat(name string) (fs.FileInfo, error) { return os.Lstat(name) }

// ResolvePath resolves symbolic links in path and returns the canonical path.
// On Windows, this also resolves directory junctions and other reparse points
// via GetFinalPathNameByHandleW.
func ResolvePath(path string) (string, error) {
	return filepath.EvalSymlinks(path)
}

// IsReparsePoint reports whether fi describes a symbolic link or (on Windows)
// any NTFS reparse point such as a directory junction or mount point.
func IsReparsePoint(fi fs.FileInfo) bool {
	return fi != nil && fi.Mode()&fs.ModeSymlink != 0
}

// IsReparseDirEntry reports whether d describes a symbolic link or (on Windows)
// any NTFS reparse point such as a directory junction or mount point.
func IsReparseDirEntry(d fs.DirEntry) bool {
	return d != nil && d.Type()&fs.ModeSymlink != 0
}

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
	return linkCountFromFileInfo(fi)
}

func linkCountFromFileInfo(fi fs.FileInfo) (uint64, error) {
	info, ok := fi.Sys().(*syscall.Stat_t)
	if !ok {
		return 0, fmt.Errorf("platform cannot count file links: %w", errors.ErrUnsupported)
	}
	//nolint:unconvert // Nlink widths differ between Darwin and Linux.
	return uint64(info.Nlink), nil
}
