package policy

import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
)

// maxDirEntriesRead bounds the listing one path component costs. A directory
// holding more cannot be searched completely and reports an incomplete lookup
// so callers fail closed rather than treating an unchecked file as clean.
const maxDirEntriesRead = 4096

// onDiskSpelling returns rel as the filesystem stores it, when that differs from
// how rel is written, whether it does, and an incomplete reason when a directory
// along the path could not be read or exceeded maxDirEntriesRead.
//
// The secret and restricted rungs match patterns against text. On APFS and NTFS
// two different texts name one file, and a table of folding rules is a claim
// about what the filesystem does, not a fact about the file: `id_rſa`, a name
// that is canonically equivalent to another under the volume's own comparison,
// or any orbit a Unicode revision adds, passes a pattern that was written for
// the other spelling. For a path that already exists the question has an exact
// answer — which directory entry is this file — so each component is matched
// against its directory's entries by identity (os.SameFile) and the stored name
// is what the pattern check runs on a second time. It is the portable form of
// asking the kernel for the path an open file descriptor has (F_GETPATH).
//
// A path that does not exist yet has no stored spelling; the folded pattern
// match is all there is to ask, which is why both checks exist.
func onDiskSpelling(root, rel string) (string, bool, string) {
	if root == "" || rel == "" {
		return "", false, ""
	}
	parts := strings.Split(rel, "/")
	dir := root
	stored := make([]string, 0, len(parts))
	for i, part := range parts {
		want, err := os.Lstat(filepath.Join(dir, part))
		if err != nil {
			if !isMissingPathErr(err) {
				return "", false, "path could not be inspected: " + err.Error()
			}
			stored = append(stored, parts[i:]...)
			break
		}
		name, incomplete := storedName(dir, part, want)
		if incomplete != "" {
			return "", false, incomplete
		}
		stored = append(stored, name)
		dir = filepath.Join(dir, name)
	}
	spelled := strings.Join(stored, "/")
	return spelled, spelled != rel, ""
}

// storedName is the entry of dir that is the file named by part, and an
// incomplete reason when dir could not be read or held more than
// maxDirEntriesRead entries without finding part. The exact spelling is looked
// for first, in chunks, so the common case reads one chunk of a directory.
func storedName(dir, part string, want os.FileInfo) (string, string) {
	f, err := os.Open(dir)
	if err != nil {
		return part, "directory could not be read: " + err.Error()
	}
	defer f.Close()
	var others []os.DirEntry
	read := 0
	eof := false
	for read < maxDirEntriesRead {
		entries, err := f.ReadDir(256)
		for _, e := range entries {
			if e.Name() == part {
				return part, ""
			}
			others = append(others, e)
		}
		read += len(entries)
		if err == io.EOF {
			eof = true
			break
		}
		if err != nil {
			return part, "directory could not be read: " + err.Error()
		}
		if len(entries) == 0 {
			eof = true
			break
		}
	}
	for _, e := range others {
		if info, err := e.Info(); err == nil && os.SameFile(info, want) {
			return e.Name(), ""
		}
	}
	if !eof {
		more, err := f.ReadDir(1)
		if err == nil && len(more) > 0 {
			return part, fmt.Sprintf("directory has more than %d entries", maxDirEntriesRead)
		}
		if err != nil && err != io.EOF {
			return part, "directory could not be read: " + err.Error()
		}
	}
	return part, ""
}
