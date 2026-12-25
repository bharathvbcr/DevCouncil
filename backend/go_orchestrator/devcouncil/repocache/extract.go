package repocache

import (
	"archive/tar"
	"compress/gzip"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strings"
)

const (
	// DefaultMaxArchiveBytes bounds total decompressed bytes written while
	// extracting a redeemed checkout archive (512 MiB).
	DefaultMaxArchiveBytes int64 = 512 << 20
	// DefaultMaxFileBytes bounds the decompressed size of any single file in a
	// redeemed checkout archive (128 MiB).
	DefaultMaxFileBytes int64 = 128 << 20
	// DefaultMaxArchiveFiles bounds the total number of tar entries processed
	// while extracting a redeemed checkout archive.
	DefaultMaxArchiveFiles = 100_000
	// DefaultMaxSnapshotBytes bounds the DevMap snapshot the exporter embeds
	// under snapshotStoreDir (1 GiB). A store is one database that outgrows the
	// per-file limit of a source tree, so it has its own.
	DefaultMaxSnapshotBytes int64 = 1 << 30

	// snapshotStoreDir is where an exported checkout carries its snapshot.
	snapshotStoreDir = ".devcouncil"

	// maxTrailingBytes bounds what may follow the end-of-archive marker. Tar
	// writers pad the last record (10 KiB for git archive).
	maxTrailingBytes = 1 << 20
)

// ExtractLimits bounds resource usage when extracting an untrusted or redeemed
// checkout archive. Zero or negative fields fall back to package defaults.
type ExtractLimits struct {
	MaxTotalBytes int64
	MaxFileBytes  int64
	MaxFiles      int
	// MaxSnapshotBytes bounds the entries under .devcouncil/, which do not
	// count against MaxTotalBytes or MaxFileBytes.
	MaxSnapshotBytes int64
}

func (l ExtractLimits) normalized() ExtractLimits {
	if l.MaxTotalBytes <= 0 {
		l.MaxTotalBytes = DefaultMaxArchiveBytes
	}
	if l.MaxFileBytes <= 0 {
		l.MaxFileBytes = DefaultMaxFileBytes
	}
	if l.MaxFileBytes > l.MaxTotalBytes {
		l.MaxFileBytes = l.MaxTotalBytes
	}
	if l.MaxFiles <= 0 {
		l.MaxFiles = DefaultMaxArchiveFiles
	}
	if l.MaxSnapshotBytes <= 0 {
		l.MaxSnapshotBytes = DefaultMaxSnapshotBytes
	}
	return l
}

// ExtractResult summarizes a successfully extracted checkout archive.
type ExtractResult struct {
	LeaseID    string
	Files      int
	TotalBytes int64
}

// ExtractCheckoutArchive streams a gzip-compressed tar archive from r into an
// existing, empty destination directory destDir while enforcing strict path
// containment, entry-type allowlisting, and decompression limits.
//
// Security invariants:
//   - destDir must already exist, be a directory, and be empty.
//   - Rejects absolute paths, `..` traversal segments, backslashes, Windows
//     drive prefixes, and NUL bytes.
//   - Allows only regular files (`tar.TypeReg`) and directories (`tar.TypeDir`);
//     rejects symlinks (`tar.TypeSymlink`), hard links (`tar.TypeLink`), device
//     nodes, FIFOs, and any other special entry types.
//   - Enforces MaxTotalBytes, MaxFileBytes, and MaxFiles using bounded reads
//     to prevent archive bombs.
//   - Creates regular files exclusively (`O_EXCL`) with sanitized permission
//     bits (no setuid/setgid/sticky).
func ExtractCheckoutArchive(r io.Reader, destDir string, limits ExtractLimits) (ExtractResult, error) {
	if r == nil {
		return ExtractResult{}, errors.New("archive reader is nil")
	}
	if strings.TrimSpace(destDir) == "" || strings.ContainsRune(destDir, '\x00') {
		return ExtractResult{}, errors.New("invalid destination directory")
	}
	absDest, err := filepath.Abs(destDir)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("resolve destination directory: %w", err)
	}
	cleanDest := filepath.Clean(absDest)
	info, err := os.Lstat(cleanDest)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("stat destination directory: %w", err)
	}
	if !info.IsDir() {
		return ExtractResult{}, errors.New("destination path is not a directory")
	}
	entries, err := os.ReadDir(cleanDest)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("read destination directory: %w", err)
	}
	if len(entries) > 0 {
		return ExtractResult{}, errors.New("destination directory must be empty")
	}

	lim := limits.normalized()

	gz, err := gzip.NewReader(r)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("open gzip stream: %w", err)
	}
	defer func() { _ = gz.Close() }()

	tr := tar.NewReader(gz)
	var result ExtractResult
	entryCount := 0
	var snapshotBytes int64

	for {
		hdr, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return ExtractResult{}, fmt.Errorf("read tar header: %w", err)
		}

		entryCount++
		if entryCount > lim.MaxFiles {
			return ExtractResult{}, fmt.Errorf("archive exceeds maximum entry count (%d)", lim.MaxFiles)
		}

		rel, err := sanitizeTarPath(hdr.Name)
		if err != nil {
			return ExtractResult{}, fmt.Errorf("reject archive entry %q: %w", hdr.Name, err)
		}

		switch hdr.Typeflag {
		case tar.TypeDir:
			if rel == "." {
				continue
			}
			target, err := resolveContainedPath(cleanDest, rel)
			if err != nil {
				return ExtractResult{}, err
			}
			if err := os.MkdirAll(target, 0o700); err != nil {
				return ExtractResult{}, fmt.Errorf("create directory %q: %w", rel, err)
			}

		case tar.TypeReg:
			if rel == "." {
				return ExtractResult{}, errors.New("regular file cannot target archive root")
			}
			if hdr.Size < 0 {
				return ExtractResult{}, fmt.Errorf("archive entry %q has negative size", rel)
			}
			fileLimit, totalLimit, used := lim.MaxFileBytes, lim.MaxTotalBytes, result.TotalBytes-snapshotBytes
			isSnapshot := strings.HasPrefix(rel, snapshotStoreDir+"/")
			if isSnapshot {
				fileLimit, totalLimit, used = lim.MaxSnapshotBytes, lim.MaxSnapshotBytes, snapshotBytes
			}
			if hdr.Size > fileLimit {
				return ExtractResult{}, fmt.Errorf("archive entry %q exceeds max file size (%d bytes)", rel, fileLimit)
			}
			if hdr.Size > totalLimit-used {
				return ExtractResult{}, fmt.Errorf("archive exceeds max total size (%d bytes)", totalLimit)
			}

			target, err := resolveContainedPath(cleanDest, rel)
			if err != nil {
				return ExtractResult{}, err
			}
			if err := os.MkdirAll(filepath.Dir(target), 0o700); err != nil {
				return ExtractResult{}, fmt.Errorf("create parent directory for %q: %w", rel, err)
			}

			mode := os.FileMode(hdr.Mode)&0o755 | 0o600
			f, err := os.OpenFile(target, os.O_CREATE|os.O_WRONLY|os.O_EXCL, mode)
			if err != nil {
				return ExtractResult{}, fmt.Errorf("create file %q: %w", rel, err)
			}

			maxAllowed := min(fileLimit, totalLimit-used)
			written, copyErr := io.Copy(f, io.LimitReader(tr, maxAllowed+1))
			closeErr := f.Close()
			if copyErr != nil {
				return ExtractResult{}, fmt.Errorf("write file %q: %w", rel, copyErr)
			}
			if closeErr != nil {
				return ExtractResult{}, fmt.Errorf("close file %q: %w", rel, closeErr)
			}
			if written > maxAllowed {
				return ExtractResult{}, fmt.Errorf("archive entry %q exceeded decompression size limit", rel)
			}
			result.Files++
			result.TotalBytes += written
			if isSnapshot {
				snapshotBytes += written
			}

		case tar.TypeSymlink:
			return ExtractResult{}, fmt.Errorf("archive entry %q is a forbidden symlink", hdr.Name)
		case tar.TypeLink:
			return ExtractResult{}, fmt.Errorf("archive entry %q is a forbidden hard link", hdr.Name)
		case tar.TypeChar, tar.TypeBlock, tar.TypeFifo:
			return ExtractResult{}, fmt.Errorf("archive entry %q is a forbidden special file (type %q)", hdr.Name, hdr.Typeflag)
		default:
			return ExtractResult{}, fmt.Errorf("archive entry %q has unsupported tar type %q", hdr.Name, hdr.Typeflag)
		}
	}

	// The tar reader stops at its end marker. gzip checks the CRC and length
	// only when the stream is read to its end, so read the padding too.
	trailing, err := io.Copy(io.Discard, io.LimitReader(gz, maxTrailingBytes+1))
	if err != nil {
		return ExtractResult{}, fmt.Errorf("verify gzip stream trailer: %w", err)
	}
	if trailing > maxTrailingBytes {
		return ExtractResult{}, fmt.Errorf("more than %d bytes follow after the archive", maxTrailingBytes)
	}
	return result, nil
}

func sanitizeTarPath(name string) (string, error) {
	if name == "" {
		return "", errors.New("empty path")
	}
	if strings.ContainsRune(name, '\x00') {
		return "", errors.New("path contains NUL byte")
	}
	if strings.ContainsRune(name, '\\') {
		return "", errors.New("path contains backslash")
	}
	if strings.HasPrefix(name, "/") {
		return "", errors.New("absolute path is forbidden")
	}

	// Reject any raw `..` segment before cleaning so `a/../../b` or `a/../b`
	// cannot obscure traversal intent.
	for _, seg := range strings.Split(name, "/") {
		if seg == ".." {
			return "", errors.New("path traversal segment '..' is forbidden")
		}
		if strings.ContainsRune(seg, ':') && seg == strings.Split(name, "/")[0] {
			return "", errors.New("drive-prefixed path is forbidden")
		}
	}

	clean := path.Clean(name)
	if clean == ".." || strings.HasPrefix(clean, "../") || strings.HasPrefix(clean, "/") {
		return "", errors.New("path escapes archive root")
	}
	return clean, nil
}

func resolveContainedPath(cleanDest, cleanRel string) (string, error) {
	target := filepath.Join(cleanDest, filepath.FromSlash(cleanRel))
	rel, err := filepath.Rel(cleanDest, target)
	if err != nil {
		return "", fmt.Errorf("resolve relative target %q: %w", cleanRel, err)
	}
	if rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) || filepath.IsAbs(rel) {
		return "", fmt.Errorf("target path %q escapes destination directory", cleanRel)
	}
	return target, nil
}
