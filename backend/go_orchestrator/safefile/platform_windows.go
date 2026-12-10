package safefile

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
)

// Go 1.26 forwards FILE_FLAG_OPEN_REPARSE_POINT in both os.OpenFile and
// os.Root.OpenFile. It opens the link itself instead of its target. Inspect
// that pinned handle before permitting content reads or writes.
const noFollowFlags = syscall.FILE_FLAG_OPEN_REPARSE_POINT | syscall.O_CLOEXEC

// Root.Stat captures identity from a handle immediately. Ordinary Windows
// os.Stat can defer identity retrieval to a later exclusive-share CreateFile,
// which would both re-resolve the old path and conflict with our held roots.
func pathStat(name string, follow bool) (info fs.FileInfo, result error) {
	root, err := os.OpenRoot(filepath.Dir(name))
	if err != nil {
		return nil, err
	}
	defer func() {
		// Joined only when the close failed. errors.Join(err, nil) is still a
		// wrapper, and os.IsNotExist does not look through one, so joining
		// unconditionally made every missing leaf look like some other error.
		if closeErr := root.Close(); closeErr != nil {
			result = errors.Join(result, closeErr)
		}
	}()
	if follow {
		return root.Stat(filepath.Base(name))
	}
	return root.Lstat(filepath.Base(name))
}

func Stat(name string) (fs.FileInfo, error)  { return pathStat(name, true) }
func Lstat(name string) (fs.FileInfo, error) { return pathStat(name, false) }

func handleInfo(f *os.File) (syscall.ByHandleFileInformation, error) {
	var info syscall.ByHandleFileInformation
	err := syscall.GetFileInformationByHandle(syscall.Handle(f.Fd()), &info)
	runtime.KeepAlive(f)
	return info, err
}

func validateHandle(f *os.File) error {
	info, err := handleInfo(f)
	if err != nil {
		return err
	}
	if info.FileAttributes&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0 {
		return errors.New("refusing a reparse point")
	}
	kind, err := syscall.GetFileType(syscall.Handle(f.Fd()))
	runtime.KeepAlive(f)
	if err != nil {
		return err
	}
	if kind != syscall.FILE_TYPE_DISK {
		return errors.New("not a disk file")
	}
	return nil
}

// LinkCount uses the same open handle used for I/O; Win32FileAttributeData
// returned by FileInfo.Sys does not contain the number of hard links.
func LinkCount(f *os.File) (uint64, error) {
	info, err := handleInfo(f)
	return uint64(info.NumberOfLinks), err
}

// IsReparsePointInfo reports whether info describes a Windows reparse point
// (including directory junctions and mount points). Go 1.23+ marks non-symlink
// reparse points with fs.ModeIrregular; checking FILE_ATTRIBUTE_REPARSE_POINT
// via Win32FileAttributeData catches any reparse point regardless of mode bits.
func IsReparsePointInfo(info fs.FileInfo) bool {
	if info == nil {
		return false
	}
	if info.Mode()&fs.ModeIrregular != 0 {
		return true
	}
	if sys, ok := info.Sys().(*syscall.Win32FileAttributeData); ok {
		return sys.FileAttributes&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0
	}
	return false
}

// IsReparsePoint reports whether path is a Windows reparse point without
// following it.
func IsReparsePoint(path string) (bool, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return false, err
	}
	if IsReparsePointInfo(info) {
		return true, nil
	}
	if _, ok := info.Sys().(*syscall.Win32FileAttributeData); ok {
		return false, nil
	}
	p, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return false, err
	}
	attrs, err := syscall.GetFileAttributes(p)
	if err != nil {
		return false, err
	}
	return attrs&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0, nil
}

// IsReparsePointEntry reports whether a directory entry is a Windows reparse
// point without following it.
func IsReparsePointEntry(path string, d fs.DirEntry) (bool, error) {
	if d != nil {
		if d.Type()&fs.ModeIrregular != 0 {
			return true, nil
		}
		if info, err := d.Info(); err == nil {
			if IsReparsePointInfo(info) {
				return true, nil
			}
			if _, ok := info.Sys().(*syscall.Win32FileAttributeData); ok {
				return false, nil
			}
		}
	}
	return IsReparsePoint(path)
}

// CheckNoReparsePoints verifies that no existing component from root down to
// target is a Windows reparse point.
func CheckNoReparsePoints(root, target string) error {
	return checkNoReparsePoints(root, target, false)
}

// CheckNoNonSymlinkReparsePoints verifies that no existing component from root
// down to target is a non-symlink Windows reparse point (such as a directory
// junction or mount point).
func CheckNoNonSymlinkReparsePoints(root, target string) error {
	return checkNoReparsePoints(root, target, true)
}

func checkNoReparsePoints(root, target string, ignoreSymlinks bool) error {
	cleanRoot := filepath.Clean(root)
	cleanTarget := filepath.Clean(target)
	rel, err := filepath.Rel(cleanRoot, cleanTarget)
	if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		// Target is not lexically beneath root; check target itself if it exists.
		if err := checkSingleComponent(cleanTarget, ignoreSymlinks); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	if rel == "." {
		if err := checkSingleComponent(cleanTarget, ignoreSymlinks); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	cur := cleanRoot
	for _, part := range strings.Split(rel, string(filepath.Separator)) {
		if part == "" || part == "." {
			continue
		}
		cur = filepath.Join(cur, part)
		if err := checkSingleComponent(cur, ignoreSymlinks); err != nil {
			if errors.Is(err, fs.ErrNotExist) {
				return nil
			}
			return err
		}
	}
	return nil
}

func checkSingleComponent(path string, ignoreSymlinks bool) error {
	info, err := os.Lstat(path)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return fs.ErrNotExist
		}
		return fmt.Errorf("inspecting %q for Windows reparse points: %w", path, err)
	}
	if ignoreSymlinks && info.Mode()&fs.ModeSymlink != 0 {
		return nil
	}
	if IsReparsePointInfo(info) {
		return ErrReparsePoint
	}
	if _, ok := info.Sys().(*syscall.Win32FileAttributeData); ok {
		return nil
	}
	p, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return fmt.Errorf("inspecting %q for Windows reparse points: %w", path, err)
	}
	attrs, err := syscall.GetFileAttributes(p)
	if err != nil {
		return fmt.Errorf("inspecting %q for Windows reparse points: %w", path, err)
	}
	if attrs&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0 {
		return ErrReparsePoint
	}
	return nil
}
