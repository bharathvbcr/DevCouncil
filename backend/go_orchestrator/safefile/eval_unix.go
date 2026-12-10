//go:build !windows

package safefile

import (
	"io/fs"
	"os"
	"path/filepath"
)

// EvalSymlinks resolves symbolic links in path to its canonical filesystem path.
// On non-Windows platforms this delegates directly to filepath.EvalSymlinks.
func EvalSymlinks(path string) (string, error) {
	return filepath.EvalSymlinks(path)
}

// Readlink returns the destination of the named symbolic link.
func Readlink(name string) (string, error) {
	return os.Readlink(name)
}

// IsLinkOrReparsePoint reports whether info describes a symbolic link.
func IsLinkOrReparsePoint(info fs.FileInfo) bool {
	return info != nil && info.Mode()&fs.ModeSymlink != 0
}

// IsDirEntryLinkOrReparsePoint reports whether d describes a symbolic link.
func IsDirEntryLinkOrReparsePoint(d fs.DirEntry) (bool, error) {
	return d != nil && d.Type()&fs.ModeSymlink != 0, nil
}
