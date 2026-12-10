package verify

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// diffTooLargeError is a diff, or the files being added to one, past
// gitDiffLimit. It is its own type so a caller that scans a second, separately
// capped diff can tell the cap from a read that failed.
type diffTooLargeError struct{}

func (diffTooLargeError) Error() string {
	return fmt.Sprintf("the diff exceeds %d bytes", gitDiffLimit)
}

// binaryProbeBytes is how much of a file is inspected for a NUL before the
// supplemental diff calls it binary. Git's own binary check uses the first
// 8000 bytes; this matches the untracked-diff reader.
const binaryProbeBytes = 8192

// attachMissingDiffBytes appends a synthetic unified diff for changed paths
// whose bytes `git diff HEAD` did not carry: untracked files, and tracked
// files inside a dirty submodule (that diff is run with
// --ignore-submodules=dirty).
//
// tracked is the set of paths `git diff HEAD --name-only -z` named, which is
// exactly the set of paths the diff carries a section for. It is read from that
// NUL-delimited listing rather than parsed out of `diff --git` headers, which
// quote some names and are ambiguous for others (a name holding " b/").
//
// dirty names the submodules whose working trees hold uncommitted changes. A
// dirty submodule is never "present" because it is tracked: when its checked-out
// commit moved, the diff carries a header for it — a `Subproject commit` hunk
// that holds none of the bytes of the files edited inside it.
//
// The result is what dcverify already scans. It is capped by gitDiffLimit,
// including the diff git already returned. A path that is a symlink, escapes
// the root, or cannot be read fails the whole read — a gap, not a skip, and
// not a partial diff that looks complete. Secret paths are included; the
// host withholds their values when it builds gap evidence.
func attachMissingDiffBytes(ctx context.Context, git *proc.GitSession, root string, changed []string, tracked map[string]struct{}, dirty []string, diff string) (out string, binaryFiles map[string]struct{}, err error) {
	if len(changed) == 0 {
		return diff, nil, nil
	}
	isDirty := make(map[string]struct{}, len(dirty))
	for _, path := range dirty {
		isDirty[path] = struct{}{}
	}
	present := make(map[string]struct{}, len(tracked))
	for path := range tracked {
		if _, ok := isDirty[path]; !ok {
			present[path] = struct{}{}
		}
	}
	var missing []string
	for _, path := range changed {
		if _, ok := present[path]; ok {
			continue
		}
		missing = append(missing, path)
	}
	if len(missing) == 0 {
		return diff, nil, nil
	}
	if err := ctx.Err(); err != nil {
		return "", nil, err
	}
	if len(diff) > gitDiffLimit {
		return "", nil, diffTooLargeError{}
	}
	rootFS, err := os.OpenRoot(root)
	if err != nil {
		return "", nil, err
	}
	defer func() { err = errors.Join(err, rootFS.Close()) }()
	var b strings.Builder
	b.WriteString(diff)
	if diff != "" && !strings.HasSuffix(diff, "\n") {
		b.WriteByte('\n')
	}
	binaryFiles = map[string]struct{}{}
	for _, path := range missing {
		if err = ctx.Err(); err != nil {
			return "", nil, err
		}
		if err = appendMissingPath(ctx, git, rootFS, path, &b, present, binaryFiles); err != nil {
			return "", nil, err
		}
	}
	if len(binaryFiles) == 0 {
		binaryFiles = nil
	}
	return b.String(), binaryFiles, nil
}

func appendMissingPath(ctx context.Context, git *proc.GitSession, rootFS *os.Root, path string, b *strings.Builder, present, binaryFiles map[string]struct{}) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !pathOK(path) {
		return fmt.Errorf("cannot include %q in the diff", path)
	}
	info, err := rootFS.Lstat(path)
	if err != nil {
		return fmt.Errorf("cannot include %s: %v", path, err)
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("refusing to follow symlink %s", path)
	}
	if info.IsDir() {
		changes, err := git.SubmoduleWorktreeFiles(ctx, path)
		if err != nil {
			return err
		}
		// A dirty submodule for which git names no change at all is a
		// disagreement between two reads, not a deletion: nothing is known about
		// its bytes. A submodule whose every change is a deletion is different —
		// those changes have no bytes, and each is recorded as a deletion below.
		if changes.Empty() {
			return fmt.Errorf("cannot include %s: the submodule is dirty but git named no changed file in it", path)
		}
		for _, file := range changes.Files {
			if err := ctx.Err(); err != nil {
				return err
			}
			if _, ok := present[file]; ok {
				continue
			}
			binary, err := appendRegularFile(ctx, rootFS, file, b)
			if err != nil {
				return err
			}
			if binary && binaryFiles != nil {
				binaryFiles[file] = struct{}{}
			}
			present[file] = struct{}{}
		}
		for _, file := range changes.Deleted {
			if err := ctx.Err(); err != nil {
				return err
			}
			if _, ok := present[file]; ok {
				continue
			}
			if err := appendDeletion(ctx, file, b); err != nil {
				return err
			}
			present[file] = struct{}{}
		}
		return nil
	}
	if !info.Mode().IsRegular() {
		return fmt.Errorf("cannot include %s: not a regular file", path)
	}
	binary, err := appendRegularFile(ctx, rootFS, path, b)
	if err != nil {
		return err
	}
	if binary && binaryFiles != nil {
		binaryFiles[path] = struct{}{}
	}
	return nil
}

// appendRegularFile adds the synthetic diff of one regular file, and reports
// whether the file was binary, in which case the section names it and carries
// none of its bytes.
func appendRegularFile(ctx context.Context, rootFS *os.Root, rel string, b *strings.Builder) (binary bool, err error) {
	if err := ctx.Err(); err != nil {
		return false, err
	}
	if !pathOK(rel) {
		return false, fmt.Errorf("cannot include %q in the diff", rel)
	}
	remaining := gitDiffLimit - b.Len()
	if remaining < 0 {
		return false, diffTooLargeError{}
	}
	raw, err := readCappedFile(rootFS, rel, int64(remaining))
	if err != nil {
		return false, err
	}
	if err := ctx.Err(); err != nil {
		return false, err
	}
	return looksBinary(raw), appendFragment(ctx, b, formatSyntheticDiff(rel, raw))
}

// appendDeletion records a file deleted inside a dirty submodule as a
// header-only deletion section. There are no bytes to scan, but the change is
// named, so a diff that carries nothing else is not read as "nothing changed".
func appendDeletion(ctx context.Context, rel string, b *strings.Builder) error {
	if !pathOK(rel) {
		return fmt.Errorf("cannot include %q in the diff", rel)
	}
	a := quoteDiffPath("a/", rel)
	fragment := strings.Join([]string{
		fmt.Sprintf("diff --git %s %s", a, quoteDiffPath("b/", rel)),
		"deleted file mode 100644",
		"--- " + a,
		"+++ /dev/null",
	}, "\n")
	return appendFragment(ctx, b, fragment)
}

// appendFragment writes one diff section under the diff cap.
func appendFragment(ctx context.Context, b *strings.Builder, fragment string) error {
	if !strings.HasSuffix(fragment, "\n") {
		fragment += "\n"
	}
	if b.Len()+len(fragment) > gitDiffLimit {
		return diffTooLargeError{}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	b.WriteString(fragment)
	return nil
}

// readCappedFile reads a regular file under root without following a symlink.
// The size is checked before the read. The read itself stops at limit+1 so a
// file that grows past the cap is refused rather than buffered whole.
func readCappedFile(rootFS *os.Root, rel string, limit int64) (raw []byte, err error) {
	info, err := rootFS.Lstat(rel)
	if err != nil {
		return nil, fmt.Errorf("cannot include %s: %v", rel, err)
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return nil, fmt.Errorf("refusing to follow symlink %s", rel)
	}
	if !info.Mode().IsRegular() {
		return nil, fmt.Errorf("cannot include %s: not a regular file", rel)
	}
	if limit < 0 || info.Size() > limit {
		return nil, diffTooLargeError{}
	}
	f, err := safefile.OpenNoFollow(rootFS, rel, os.O_RDONLY, 0)
	if err != nil {
		return nil, fmt.Errorf("cannot include %s: %v", rel, err)
	}
	defer func() { err = errors.Join(err, f.Close()) }()
	opened, err := f.Stat()
	if err != nil {
		return nil, fmt.Errorf("cannot include %s: %v", rel, err)
	}
	if !opened.Mode().IsRegular() || opened.Mode()&os.ModeSymlink != 0 {
		return nil, fmt.Errorf("refusing to follow symlink %s", rel)
	}
	links, err := safefile.LinkCount(f)
	if err != nil {
		return nil, fmt.Errorf("cannot include %s: %v", rel, err)
	}
	if links != 1 {
		return nil, fmt.Errorf("cannot include %s: refused: hard-linked file", rel)
	}
	raw, err = io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil {
		return nil, fmt.Errorf("cannot include %s: %v", rel, err)
	}
	if int64(len(raw)) > limit {
		return nil, diffTooLargeError{}
	}
	return raw, nil
}

// pathOK reports whether rel is a plain relative path inside the root. Which
// characters its name holds does not matter here: a name with a newline, a
// quote or a backslash is written into the synthetic diff C-quoted, as git
// writes it, so it is read back as the one file it names.
func pathOK(rel string) bool {
	return rel != "" && !strings.ContainsRune(rel, 0) && filepath.IsLocal(filepath.FromSlash(rel))
}

// quoteDiffPath spells prefix+name the way git spells it in a diff header: raw
// unless the name holds a control character, a quote or a backslash, in which
// case it is C-quoted. (Non-ASCII bytes stay raw: the diffs git is asked for
// carry core.quotePath=false.)
func quoteDiffPath(prefix, name string) string {
	full := prefix + name
	plain := true
	for i := 0; i < len(full); i++ {
		if c := full[i]; c < 0x20 || c == 0x7f || c == '"' || c == '\\' {
			plain = false
			break
		}
	}
	if plain {
		return full
	}
	var b strings.Builder
	b.WriteByte('"')
	for i := 0; i < len(full); i++ {
		switch c := full[i]; c {
		case '\a':
			b.WriteString(`\a`)
		case '\b':
			b.WriteString(`\b`)
		case '\t':
			b.WriteString(`\t`)
		case '\n':
			b.WriteString(`\n`)
		case '\v':
			b.WriteString(`\v`)
		case '\f':
			b.WriteString(`\f`)
		case '\r':
			b.WriteString(`\r`)
		case '"':
			b.WriteString(`\"`)
		case '\\':
			b.WriteString(`\\`)
		default:
			if c < 0x20 || c == 0x7f {
				fmt.Fprintf(&b, `\%03o`, c)
			} else {
				b.WriteByte(c)
			}
		}
	}
	b.WriteByte('"')
	return b.String()
}

// looksBinary is git's own test for a binary file, over the first
// binaryProbeBytes: a NUL.
func looksBinary(raw []byte) bool {
	if len(raw) > binaryProbeBytes {
		raw = raw[:binaryProbeBytes]
	}
	return bytes.IndexByte(raw, 0) >= 0
}

func formatSyntheticDiff(rel string, raw []byte) string {
	return syntheticDiff(rel, raw, true)
}

// syntheticDiff is the diff of a whole new file. markBinary says what a file
// with a NUL in it becomes: a `Binary files differ` section that carries none of
// its bytes (the reader of the working tree is then expected to read them), or,
// when false, an ordinary section of added lines, so that bytes that exist only
// in git's object store are in the diff the scanner reads.
func syntheticDiff(rel string, raw []byte, markBinary bool) string {
	a, b := quoteDiffPath("a/", rel), quoteDiffPath("b/", rel)
	header := []string{
		fmt.Sprintf("diff --git %s %s", a, b),
		"new file mode 100644",
		"--- /dev/null",
		"+++ " + b,
	}
	if markBinary && looksBinary(raw) {
		header = append(header, fmt.Sprintf("Binary files %s and %s differ", a, b))
		return strings.Join(header, "\n")
	}
	text := string(raw)
	if text == "" {
		return strings.Join(header, "\n")
	}
	lines := strings.Split(text, "\n")
	if strings.HasSuffix(text, "\n") || strings.HasSuffix(text, "\r") {
		if len(lines) > 0 && lines[len(lines)-1] == "" {
			lines = lines[:len(lines)-1]
		}
	}
	out := append(header, fmt.Sprintf("@@ -0,0 +1,%d @@", len(lines)))
	for _, line := range lines {
		out = append(out, "+"+line)
	}
	return strings.Join(out, "\n")
}

// parseBinaryDiffPaths extracts destination paths from `Binary files ... differ`
// headers in a unified diff. Only header lines preceding any `@@ ` hunk marker
// in each `diff --git` section are inspected so added source lines containing
// the phrase are never misclassified as binary files.
func parseBinaryDiffPaths(diff string) map[string]struct{} {
	if strings.TrimSpace(diff) == "" {
		return nil
	}
	var out map[string]struct{}
	for _, sec := range diffSections(diff) {
		for _, line := range strings.Split(sec, "\n") {
			line = strings.TrimSuffix(line, "\r")
			if strings.HasPrefix(line, "@@ ") {
				break
			}
			if !strings.HasPrefix(line, "Binary files ") || !strings.HasSuffix(line, " differ") {
				continue
			}
			path := extractBinaryDifferPath(line)
			if path == "" {
				continue
			}
			if out == nil {
				out = map[string]struct{}{}
			}
			out[path] = struct{}{}
		}
	}
	return out
}

func extractBinaryDifferPath(line string) string {
	body := strings.TrimPrefix(line, "Binary files ")
	body = strings.TrimSuffix(body, " differ")
	if strings.HasSuffix(body, " and /dev/null") {
		return ""
	}
	var dst string
	switch {
	case strings.HasPrefix(body, "/dev/null and "):
		dst = strings.TrimPrefix(body, "/dev/null and ")
	case strings.HasPrefix(body, "\""):
		// C-quoted source path: advance past the closing unescaped quote.
		end := -1
		for i := 1; i < len(body); i++ {
			if body[i] == '\\' && i+1 < len(body) {
				i++
				continue
			}
			if body[i] == '"' {
				end = i
				break
			}
		}
		if end < 0 || !strings.HasPrefix(body[end+1:], " and ") {
			return ""
		}
		dst = body[end+1+len(" and "):]
	default:
		if idx := strings.LastIndex(body, " and \"b/"); idx >= 0 {
			dst = body[idx+len(" and "):]
		} else if idx := strings.LastIndex(body, " and b/"); idx >= 0 {
			dst = body[idx+len(" and "):]
		} else {
			return ""
		}
	}
	if dst == "/dev/null" {
		return ""
	}
	unquoted := unquoteDiffPath(dst)
	if !strings.HasPrefix(unquoted, "b/") {
		return ""
	}
	return strings.TrimPrefix(unquoted, "b/")
}

// unquoteDiffPath is the inverse of quoteDiffPath for git C-quoted diff paths.
func unquoteDiffPath(raw string) string {
	if len(raw) < 2 || raw[0] != '"' || raw[len(raw)-1] != '"' {
		return raw
	}
	inner := raw[1 : len(raw)-1]
	var out []byte
	for i := 0; i < len(inner); i++ {
		if inner[i] != '\\' || i+1 >= len(inner) {
			out = append(out, inner[i])
			continue
		}
		i++
		switch inner[i] {
		case 'a':
			out = append(out, '\a')
		case 'b':
			out = append(out, '\b')
		case 't':
			out = append(out, '\t')
		case 'n':
			out = append(out, '\n')
		case 'v':
			out = append(out, '\v')
		case 'f':
			out = append(out, '\f')
		case 'r':
			out = append(out, '\r')
		case '"':
			out = append(out, '"')
		case '\\':
			out = append(out, '\\')
		default:
			if inner[i] >= '0' && inner[i] <= '7' && i+2 < len(inner) &&
				inner[i+1] >= '0' && inner[i+1] <= '7' &&
				inner[i+2] >= '0' && inner[i+2] <= '7' {
				val := (inner[i]-'0')*64 + (inner[i+1]-'0')*8 + (inner[i+2] - '0')
				out = append(out, val)
				i += 2
			} else {
				out = append(out, inner[i])
			}
		}
	}
	return string(out)
}
