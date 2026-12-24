package safefile

import (
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"unsafe"
)

var (
	modKernel32                   = syscall.NewLazyDLL("kernel32.dll")
	procGetFinalPathNameByHandleW = modKernel32.NewProc("GetFinalPathNameByHandleW")
)

// Go 1.26 forwards FILE_FLAG_OPEN_REPARSE_POINT in both os.OpenFile and
// os.Root.OpenFile. It opens the link itself instead of its target. Inspect
// that pinned handle before permitting content reads or writes.
const noFollowFlags = syscall.FILE_FLAG_OPEN_REPARSE_POINT | syscall.O_CLOEXEC

// ResolvePath resolves symbolic links, directory junctions, and other NTFS
// reparse points in path using GetFinalPathNameByHandleW. Go 1.23+ leaves
// Windows directory junctions unresolved in filepath.EvalSymlinks, so callers
// performing containment or canonicalization checks must use ResolvePath.
func ResolvePath(path string) (string, error) {
	resolved, evalErr := filepath.EvalSymlinks(path)
	if errors.Is(evalErr, syscall.ENOTDIR) {
		// EvalSymlinks takes a junction for a file, so a path through one ends
		// here too. Windows follows it when it opens the path, and the handle
		// names the real target.
		resolved = path
	} else if evalErr != nil {
		return "", evalErr
	}
	name, err := syscall.UTF16PtrFromString(resolved)
	if err != nil {
		return "", err
	}
	handle, err := syscall.CreateFile(
		name,
		0,
		syscall.FILE_SHARE_READ|syscall.FILE_SHARE_WRITE|syscall.FILE_SHARE_DELETE,
		nil,
		syscall.OPEN_EXISTING,
		syscall.FILE_FLAG_BACKUP_SEMANTICS,
		0,
	)
	if err != nil {
		if evalErr != nil {
			return "", evalErr
		}
		return "", err
	}
	defer syscall.CloseHandle(handle)

	buf := make([]uint16, 260)
	for {
		r1, _, callErr := procGetFinalPathNameByHandleW.Call(
			uintptr(handle),
			uintptr(unsafe.Pointer(&buf[0])),
			uintptr(len(buf)),
			0, // VOLUME_NAME_DOS
		)
		if r1 == 0 {
			if callErr != nil && callErr != syscall.Errno(0) {
				return "", callErr
			}
			return "", errors.New("GetFinalPathNameByHandleW failed")
		}
		if int(r1) < len(buf) {
			final := syscall.UTF16ToString(buf[:r1])
			final = stripWindowsExtendedPrefix(final)
			return filepath.Clean(final), nil
		}
		// r1 is the required buffer length including the terminating NUL.
		buf = make([]uint16, r1+1)
	}
}

func stripWindowsExtendedPrefix(p string) string {
	if rest, ok := strings.CutPrefix(p, `\\?\UNC\`); ok {
		return `\\` + rest
	}
	return strings.TrimPrefix(p, `\\?\`)
}

// IsReparsePoint reports whether fi describes a symbolic link or any NTFS
// reparse point (including directory junctions and mount points).
func IsReparsePoint(fi fs.FileInfo) bool {
	if fi == nil {
		return false
	}
	if fi.Mode()&fs.ModeSymlink != 0 {
		return true
	}
	if fad, ok := fi.Sys().(*syscall.Win32FileAttributeData); ok {
		return fad.FileAttributes&syscall.FILE_ATTRIBUTE_REPARSE_POINT != 0
	}
	return false
}

// IsReparseDirEntry reports whether d describes a symbolic link or any NTFS
// reparse point (including directory junctions and mount points).
func IsReparseDirEntry(d fs.DirEntry) bool {
	if d == nil {
		return false
	}
	if d.Type()&fs.ModeSymlink != 0 {
		return true
	}
	if info, err := d.Info(); err == nil {
		return IsReparsePoint(info)
	}
	return d.Type()&fs.ModeIrregular != 0
}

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
