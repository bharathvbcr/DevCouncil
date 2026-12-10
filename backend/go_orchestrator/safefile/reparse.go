package safefile

import "errors"

// ErrReparsePoint reports that a path component is a Windows reparse point
// (such as a directory junction or mount point), which containment policy
// refuses to traverse.
var ErrReparsePoint = errors.New("path traverses a Windows reparse point or junction, which is refused by containment policy")
