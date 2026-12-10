//go:build windows

package safefile

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"syscall"
	"unsafe"
)

const (
	// finalPathDOS combines FILE_NAME_NORMALIZED (0) and VOLUME_NAME_DOS (0)
	// for GetFinalPathNameByHandleW.
	finalPathDOS = 0

	// maxFinalPathUnits caps buffer growth for GetFinalPathNameByHandleW
	// (matching Win32 MAX_LONG_PATH = 32768 UTF-16 code units).
	maxFinalPathUnits = 32768

	// maxFinalPathAttempts bounds retries if the path grows between calls.
	maxFinalPathAttempts = 4
)

var (
	kernel32                      = syscall.NewLazyDLL("kernel32.dll")
	procGetFinalPathNameByHandleW = kernel32.NewProc("GetFinalPathNameByHandleW")
)

// EvalSymlinks resolves both symbolic links and Windows directory junctions
// (reparse points) to their canonical filesystem path.
//
// Since Go 1.23, filepath.EvalSymlinks leaves Windows directory junctions
// unresolved. Opening the existing target with FILE_FLAG_BACKUP_SEMANTICS
// (without FILE_FLAG_OPEN_REPARSE_POINT) and querying
// GetFinalPathNameByHandleW follows both symbolic links and directory junctions
// to the kernel's canonical target path.
//
// If path does not exist or is a dangling symlink/junction, EvalSymlinks
// returns an error so callers can either fail closed or inspect the link via
// IsLinkOrReparsePoint and Readlink.
func EvalSymlinks(path string) (string, error) {
	if path == "" {
		return "", os.ErrInvalid
	}
	namePtr, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return "", err
	}
	h, err := syscall.CreateFile(
		namePtr,
		0,
		syscall.FILE_SHARE_READ|syscall.FILE_SHARE_WRITE|syscall.FILE_SHARE_DELETE,
		nil,
		syscall.OPEN_EXISTING,
		syscall.FILE_FLAG_BACKUP_SEMANTICS,
		0,
	)
	if err != nil {
		return "", err
	}
	defer func() { _ = syscall.CloseHandle(h) }()

	final, err := finalPathByHandle(h)
	if err != nil {
		return "", err
	}
	return filepath.Clean(normalizeWindowsFinalPath(final)), nil
}

// finalPathByHandle queries GetFinalPathNameByHandleW in a bounded
// buffer-growth loop and fails closed on any API error, empty path, or length
// exceeding maxFinalPathUnits.
func finalPathByHandle(h syscall.Handle) (string, error) {
	if err := procGetFinalPathNameByHandleW.Find(); err != nil {
		return "", fmt.Errorf("loading GetFinalPathNameByHandleW: %w", err)
	}
	size := uint32(syscall.MAX_PATH + 1)
	for range maxFinalPathAttempts {
		buf := make([]uint16, size)
		r1, _, callErr := procGetFinalPathNameByHandleW.Call(
			uintptr(h),
			uintptr(unsafe.Pointer(&buf[0])),
			uintptr(size),
			finalPathDOS,
		)
		if r1 == 0 {
			if errors.Is(callErr, syscall.ERROR_INSUFFICIENT_BUFFER) {
				size *= 2
				if size > maxFinalPathUnits {
					return "", fmt.Errorf("GetFinalPathNameByHandleW: path exceeds %d UTF-16 units", maxFinalPathUnits)
				}
				continue
			}
			if callErr != nil && callErr != syscall.Errno(0) {
				return "", fmt.Errorf("GetFinalPathNameByHandleW: %w", callErr)
			}
			return "", errors.New("GetFinalPathNameByHandleW: returned empty path")
		}
		if r1 > maxFinalPathUnits {
			return "", fmt.Errorf("GetFinalPathNameByHandleW: path requires %d UTF-16 units, exceeding %d", r1, maxFinalPathUnits)
		}
		n := uint32(r1)
		if n < size {
			return syscall.UTF16ToString(buf[:n]), nil
		}
		size = n + 1
		if size > maxFinalPathUnits {
			return "", fmt.Errorf("GetFinalPathNameByHandleW: path requires %d UTF-16 units, exceeding %d", size, maxFinalPathUnits)
		}
	}
	return "", errors.New("GetFinalPathNameByHandleW: buffer size did not converge")
}

// Readlink returns the destination of the named symbolic link or Windows
// directory junction, with any extended-length or NT prefix normalized.
func Readlink(name string) (string, error) {
	target, err := os.Readlink(name)
	if err != nil {
		return "", err
	}
	return normalizeWindowsFinalPath(target), nil
}

// IsLinkOrReparsePoint reports whether info describes a symbolic link, an
// irregular file mode (such as a Windows directory junction in Go 1.23+), or
// any file carrying FILE_ATTRIBUTE_REPARSE_POINT.
func IsLinkOrReparsePoint(info fs.FileInfo) bool {
	if info == nil {
		return false
	}
	mode := info.Mode()
	if mode&(fs.ModeSymlink|fs.ModeIrregular) != 0 {
		return true
	}
	if attr, ok := info.Sys().(*syscall.Win32FileAttributeData); ok && attr != nil {
		return attr.FileAttributes&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0
	}
	return false
}

// IsDirEntryLinkOrReparsePoint reports whether d describes a symbolic link or
// Windows reparse point (including directory junctions). On Windows, d.Info()
// reads cached WIN32_FIND_DATA without an extra syscall, allowing
// FILE_ATTRIBUTE_REPARSE_POINT to be checked even when ModeIrregular is unset.
func IsDirEntryLinkOrReparsePoint(d fs.DirEntry) (bool, error) {
	if d == nil {
		return false, nil
	}
	if d.Type()&(fs.ModeSymlink|fs.ModeIrregular) != 0 {
		return true, nil
	}
	info, err := d.Info()
	if err != nil {
		return false, err
	}
	return IsLinkOrReparsePoint(info), nil
}
