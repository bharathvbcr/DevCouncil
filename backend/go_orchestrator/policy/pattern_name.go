package policy

import (
	"errors"
	"io/fs"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
)

// errInvalidName is Windows's ERROR_INVALID_NAME, which package syscall does
// not name.
const errInvalidName = syscall.Errno(123)

// isPatternNoFileCanHave reports whether err is Windows refusing a path because
// of a `*` or `?` in it. Windows allows neither in a name, so nothing is there
// and nothing can be made there: the path is a pattern, and is missing as it is
// where the system says so. Every other name Windows calls invalid stays one
// that could not be checked.
func isPatternNoFileCanHave(err error) bool {
	if runtime.GOOS != "windows" || !errors.Is(err, errInvalidName) {
		return false
	}
	var at *fs.PathError
	// The volume of `\\?\C:\x` holds a `?` of its own.
	return errors.As(err, &at) && strings.ContainsAny(at.Path[len(filepath.VolumeName(at.Path)):], "*?")
}
