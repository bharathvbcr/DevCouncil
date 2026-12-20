package prgateapp

import (
	"bytes"
	"container/list"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

const (
	// DefaultSnapshotCacheMaxBytes is the default on-disk LRU disk budget (2 GiB)
	// for cached read-only standalone BaseSHA devmap.sqlite snapshots.
	DefaultSnapshotCacheMaxBytes int64 = 2 << 30

	snapshotStoreFileName    = "devmap.sqlite"
	snapshotArchiveFileName  = "snapshot.tar.gz"
	snapshotManifestFileName = "manifest.json"
)

var (
	// ErrSnapshotTooLarge indicates a built BaseSHA store exceeds the configured
	// maximum disk budget of the SnapshotCache.
	ErrSnapshotTooLarge = errors.New("snapshot exceeds configured cache disk budget")

	sqliteHeaderMagic = []byte("SQLite format 3\x00")

	// snapshotSidecarSuffixes lists all optional sidecar files that travel with a
	// standalone devmap.sqlite store.
	snapshotSidecarSuffixes = []string{
		"-wal",
		"-shm",
		"-journal",
		".csr",
		".artifacts.json",
	}
)

// SnapshotKey uniquely identifies a standalone BaseSHA devmap.sqlite snapshot,
// strictly partitioned by tenant (installationID, owner, repo) and salted with
// devmap binary version and devmap_store::CURRENT_SCHEMA_VERSION.
type SnapshotKey struct {
	InstallationID int64  `json:"installation_id"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	BaseSHA        string `json:"base_sha"`
	DevMapVersion  string `json:"devmap_version"`
	SchemaVersion  int    `json:"schema_version"`
}

func (k SnapshotKey) normalize() SnapshotKey {
	return SnapshotKey{
		InstallationID: k.InstallationID,
		Owner:          strings.ToLower(strings.TrimSpace(k.Owner)),
		Repo:           strings.ToLower(strings.TrimSpace(k.Repo)),
		BaseSHA:        strings.ToLower(strings.TrimSpace(k.BaseSHA)),
		DevMapVersion:  strings.TrimSpace(k.DevMapVersion),
		SchemaVersion:  k.SchemaVersion,
	}
}

func (k SnapshotKey) valid() bool {
	return k.InstallationID > 0 && k.Owner != "" && k.Repo != "" &&
		k.BaseSHA != "" && k.DevMapVersion != "" && k.SchemaVersion > 0
}

// Hash returns a collision-resistant, path-safe hex digest for SnapshotKey.
func (k SnapshotKey) Hash() string {
	n := k.normalize()
	h := sha256.New()
	fmt.Fprintf(h, "snapshot-v1\x00%d\x00%s\x00%s\x00%s\x00%s\x00%d",
		n.InstallationID, n.Owner, n.Repo, n.BaseSHA, n.DevMapVersion, n.SchemaVersion)
	return hex.EncodeToString(h.Sum(nil))
}

type snapshotFileMeta struct {
	Name   string `json:"name"`
	Size   int64  `json:"size"`
	SHA256 string `json:"sha256"`
}

type snapshotManifest struct {
	FormatVersion  int                `json:"format_version"`
	Key            SnapshotKey        `json:"key"`
	KeyHash        string             `json:"key_hash"`
	TotalBytes     int64              `json:"total_bytes"`
	CreatedAt      time.Time          `json:"created_at"`
	LastAccessedAt time.Time          `json:"last_accessed_at"`
	Files          []snapshotFileMeta `json:"files"`
}

type snapshotEntry struct {
	keyHash      string
	dirPath      string
	totalBytes   int64
	lastAccessed time.Time
	files        []snapshotFileMeta
	elem         *list.Element
	pins         int
	evictPending bool
}

// SnapshotCache is a bounded, concurrency-safe, disk-backed LRU cache of
// read-only standalone `devmap.sqlite` base index snapshots.
//
// Invariants:
//   - All keys are partitioned by (installationID, owner, repo) and salted by
//     (devmapVersion, schemaVersion).
//   - Publications write into a temp staging dir, validate SQLite magic and
//     SHA-256 digests, chmod files to 0o444 (read-only), and atomically rename
//     into place.
//   - Restores copy (or reflink on supported Linux filesystems) into writable
//     0o600 files inside the caller's ephemeral checkout and verify every
//     digest; any integrity failure cleans the destination, evicts the corrupt
//     entry, and returns (false, err) so callers fall back to a cold build.
type SnapshotCache struct {
	mu           sync.Mutex
	rootDir      string
	snapshotsDir string
	maxBytes     int64
	now          func() time.Time
	entries      map[string]*snapshotEntry
	lru          *list.List // front = most recently used
	totalBytes   int64
}

// NewSnapshotCache initializes (or reloads) a bounded disk-backed SnapshotCache
// under rootDir with the given maxBytes disk budget.
func NewSnapshotCache(rootDir string, maxBytes int64) (*SnapshotCache, error) {
	rootDir = strings.TrimSpace(rootDir)
	if rootDir == "" {
		return nil, errors.New("snapshot cache root directory is empty")
	}
	if maxBytes <= 0 {
		maxBytes = DefaultSnapshotCacheMaxBytes
	}
	snapshotsDir := filepath.Join(rootDir, "snapshots")
	if err := os.MkdirAll(snapshotsDir, 0o700); err != nil {
		return nil, fmt.Errorf("create snapshot cache directory: %w", err)
	}

	c := &SnapshotCache{
		rootDir:      rootDir,
		snapshotsDir: snapshotsDir,
		maxBytes:     maxBytes,
		now:          time.Now,
		entries:      make(map[string]*snapshotEntry),
		lru:          list.New(),
	}
	if err := c.loadExisting(); err != nil {
		return nil, err
	}
	return c, nil
}

func (c *SnapshotCache) loadExisting() error {
	dirEntries, err := os.ReadDir(c.snapshotsDir)
	if err != nil {
		return fmt.Errorf("read snapshot cache directory: %w", err)
	}
	var loaded []*snapshotEntry
	for _, de := range dirEntries {
		name := de.Name()
		fullPath := filepath.Join(c.snapshotsDir, name)
		// Clean up any abandoned staging directories from prior crashes.
		if strings.HasPrefix(name, ".tmp-") || !de.IsDir() {
			_ = forceRemoveAll(fullPath)
			continue
		}
		manifestPath := filepath.Join(fullPath, snapshotManifestFileName)
		raw, readErr := os.ReadFile(manifestPath)
		if readErr != nil {
			_ = forceRemoveAll(fullPath)
			continue
		}
		var m snapshotManifest
		if err := json.Unmarshal(raw, &m); err != nil || m.FormatVersion != 1 || m.KeyHash != name || !m.Key.valid() || len(m.Files) == 0 {
			_ = forceRemoveAll(fullPath)
			continue
		}
		if m.Key.Hash() != name {
			_ = forceRemoveAll(fullPath)
			continue
		}
		lastAcc := m.LastAccessedAt
		if lastAcc.IsZero() {
			lastAcc = m.CreatedAt
		}
		loaded = append(loaded, &snapshotEntry{
			keyHash:      m.KeyHash,
			dirPath:      fullPath,
			totalBytes:   m.TotalBytes,
			lastAccessed: lastAcc,
			files:        m.Files,
		})
	}

	// Newest accessed first so PushBack preserves MRU -> LRU order.
	sort.Slice(loaded, func(i, j int) bool {
		return loaded[i].lastAccessed.After(loaded[j].lastAccessed)
	})

	c.mu.Lock()
	defer c.mu.Unlock()
	for _, entry := range loaded {
		entry.elem = c.lru.PushBack(entry)
		c.entries[entry.keyHash] = entry
		c.totalBytes += entry.totalBytes
	}
	c.evictOverflowLocked("")
	return nil
}

// TotalBytes returns the current accounted disk usage of cached snapshots.
func (c *SnapshotCache) TotalBytes() int64 {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.totalBytes
}

// Len returns the number of cached snapshots currently tracked.
func (c *SnapshotCache) Len() int {
	if c == nil {
		return 0
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.entries)
}

// SnapshotDir returns the on-disk directory path for a cached snapshot if
// present (useful for verification and testing).
func (c *SnapshotCache) SnapshotDir(key SnapshotKey) (string, bool) {
	if c == nil {
		return "", false
	}
	k := key.normalize()
	if !k.valid() {
		return "", false
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	entry, ok := c.entries[k.Hash()]
	if !ok {
		return "", false
	}
	return entry.dirPath, true
}

// Put atomically publishes a standalone `devmap.sqlite` (and any present
// sidecars) from srcStoreDir into the read-only snapshot cache.
func (c *SnapshotCache) Put(key SnapshotKey, srcStoreDir string) error {
	if c == nil {
		return nil
	}
	k := key.normalize()
	if !k.valid() {
		return errors.New("invalid snapshot cache key")
	}
	srcDB := filepath.Join(srcStoreDir, snapshotStoreFileName)
	dbInfo, err := os.Stat(srcDB)
	if err != nil || dbInfo.IsDir() || dbInfo.Size() < int64(len(sqliteHeaderMagic)) {
		return fmt.Errorf("source devmap.sqlite unavailable or invalid in %s", srcStoreDir)
	}
	if err := verifySQLiteHeader(srcDB); err != nil {
		return fmt.Errorf("source devmap.sqlite header check failed: %w", err)
	}

	keyHash := k.Hash()
	nonce, err := randomHex8()
	if err != nil {
		return err
	}
	stageDir := filepath.Join(c.snapshotsDir, fmt.Sprintf(".tmp-%s-%s", keyHash[:12], nonce))
	if err := os.MkdirAll(stageDir, 0o700); err != nil {
		return fmt.Errorf("create snapshot staging dir: %w", err)
	}
	cleanupStage := true
	defer func() {
		if cleanupStage {
			_ = forceRemoveAll(stageDir)
		}
	}()

	candidateNames := make([]string, 0, 2+len(snapshotSidecarSuffixes))
	candidateNames = append(candidateNames, snapshotStoreFileName)
	for _, suffix := range snapshotSidecarSuffixes {
		candidateNames = append(candidateNames, snapshotStoreFileName+suffix)
	}
	candidateNames = append(candidateNames, snapshotArchiveFileName)

	var (
		filesMeta  []snapshotFileMeta
		totalBytes int64
	)
	for _, name := range candidateNames {
		srcPath := filepath.Join(srcStoreDir, name)
		info, statErr := os.Lstat(srcPath)
		if statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if name == snapshotStoreFileName {
					return fmt.Errorf("missing required %s", snapshotStoreFileName)
				}
				continue
			}
			return statErr
		}
		// Never follow symlinks from an untrusted worktree.
		if info.Mode()&os.ModeSymlink != 0 || info.IsDir() {
			if name == snapshotStoreFileName {
				return fmt.Errorf("invalid %s file mode", snapshotStoreFileName)
			}
			continue
		}
		dstPath := filepath.Join(stageDir, name)
		size, digest, copyErr := copyFileAndHash(srcPath, dstPath, 0o600)
		if copyErr != nil {
			return fmt.Errorf("stage snapshot file %s: %w", name, copyErr)
		}
		if name == snapshotStoreFileName {
			if err := verifySQLiteHeader(dstPath); err != nil {
				return fmt.Errorf("staged devmap.sqlite header check failed: %w", err)
			}
		}
		if err := os.Chmod(dstPath, 0o444); err != nil {
			return fmt.Errorf("mark snapshot file read-only %s: %w", name, err)
		}
		filesMeta = append(filesMeta, snapshotFileMeta{
			Name:   name,
			Size:   size,
			SHA256: digest,
		})
		totalBytes += size
	}

	now := c.now().UTC()
	manifest := snapshotManifest{
		FormatVersion:  1,
		Key:            k,
		KeyHash:        keyHash,
		TotalBytes:     totalBytes,
		CreatedAt:      now,
		LastAccessedAt: now,
		Files:          filesMeta,
	}
	manifestBytes, err := json.Marshal(manifest)
	if err != nil {
		return err
	}
	totalBytes += int64(len(manifestBytes))
	manifest.TotalBytes = totalBytes
	manifestBytes, err = json.Marshal(manifest)
	if err != nil {
		return err
	}

	if totalBytes > c.maxBytes {
		return ErrSnapshotTooLarge
	}

	manifestPath := filepath.Join(stageDir, snapshotManifestFileName)
	if err := os.WriteFile(manifestPath, manifestBytes, 0o444); err != nil {
		return fmt.Errorf("write snapshot manifest: %w", err)
	}

	finalDir := filepath.Join(c.snapshotsDir, keyHash)

	c.mu.Lock()
	defer c.mu.Unlock()

	if existing, ok := c.entries[keyHash]; ok {
		// Another worker already published this exact immutable BaseSHA snapshot.
		existing.lastAccessed = now
		c.lru.MoveToFront(existing.elem)
		return nil
	}

	if err := os.Rename(stageDir, finalDir); err != nil {
		// If a concurrent publisher won the race on disk, accept it cleanly.
		if _, statErr := os.Stat(finalDir); statErr == nil {
			return nil
		}
		return fmt.Errorf("publish snapshot atomically: %w", err)
	}
	cleanupStage = false

	entry := &snapshotEntry{
		keyHash:      keyHash,
		dirPath:      finalDir,
		totalBytes:   totalBytes,
		lastAccessed: now,
		files:        filesMeta,
	}
	entry.elem = c.lru.PushFront(entry)
	c.entries[keyHash] = entry
	c.totalBytes += totalBytes
	c.evictOverflowLocked(keyHash)
	return nil
}

// Restore copies (or reflinks) a cached standalone BaseSHA snapshot into
// dstStoreDir with writable 0o600 permissions and verifies per-file SHA-256
// digests and SQLite header integrity.
//
// On cache miss, returns (false, nil).
// On integrity failure, removes dstStoreDir, evicts the corrupt entry from the
// cache, and returns (false, err) so callers fall back to a cold build.
func (c *SnapshotCache) Restore(key SnapshotKey, dstStoreDir string) (bool, error) {
	if c == nil {
		return false, nil
	}
	k := key.normalize()
	if !k.valid() {
		return false, nil
	}
	keyHash := k.Hash()

	c.mu.Lock()
	entry, ok := c.entries[keyHash]
	if !ok {
		c.mu.Unlock()
		return false, nil
	}
	entry.pins++
	entry.lastAccessed = c.now().UTC()
	c.lru.MoveToFront(entry.elem)
	dirPath := entry.dirPath
	files := append([]snapshotFileMeta(nil), entry.files...)
	c.mu.Unlock()

	var restoreErr error
	defer func() {
		c.mu.Lock()
		entry.pins--
		shouldDelete := entry.evictPending && entry.pins == 0
		c.mu.Unlock()
		if shouldDelete {
			_ = forceRemoveAll(dirPath)
		}
	}()

	if err := os.MkdirAll(dstStoreDir, 0o700); err != nil {
		return false, fmt.Errorf("create destination store dir: %w", err)
	}

	hasDB := false
	for _, fm := range files {
		if fm.Name == "" || strings.Contains(fm.Name, "/") || strings.Contains(fm.Name, "\\") || fm.Name == "." || fm.Name == ".." {
			restoreErr = fmt.Errorf("invalid snapshot file name %q", fm.Name)
			break
		}
		if fm.Name == snapshotStoreFileName {
			hasDB = true
		}
		srcPath := filepath.Join(dirPath, fm.Name)
		dstPath := filepath.Join(dstStoreDir, fm.Name)
		gotSize, gotDigest, err := cloneOrCopyAndVerify(srcPath, dstPath, 0o600)
		if err != nil {
			restoreErr = fmt.Errorf("restore snapshot file %s: %w", fm.Name, err)
			break
		}
		if gotSize != fm.Size || !strings.EqualFold(gotDigest, fm.SHA256) {
			restoreErr = fmt.Errorf("integrity mismatch for %s (size=%d/%d digest=%s/%s)", fm.Name, gotSize, fm.Size, gotDigest, fm.SHA256)
			break
		}
		if fm.Name == snapshotStoreFileName {
			if err := verifySQLiteHeader(dstPath); err != nil {
				restoreErr = fmt.Errorf("restored devmap.sqlite header check failed: %w", err)
				break
			}
		}
	}
	if restoreErr == nil && !hasDB {
		restoreErr = errors.New("snapshot manifest missing devmap.sqlite")
	}

	if restoreErr != nil {
		_ = forceRemoveAll(dstStoreDir)
		c.Invalidate(k)
		return false, restoreErr
	}
	return true, nil
}

// Invalidate removes a snapshot entry from the cache and deletes its files
// once no active Restore holds a pin on it.
func (c *SnapshotCache) Invalidate(key SnapshotKey) {
	if c == nil {
		return
	}
	k := key.normalize()
	if !k.valid() {
		return
	}
	keyHash := k.Hash()

	var deletePath string
	c.mu.Lock()
	if entry, ok := c.entries[keyHash]; ok {
		delete(c.entries, keyHash)
		if entry.elem != nil {
			c.lru.Remove(entry.elem)
			entry.elem = nil
		}
		c.totalBytes -= entry.totalBytes
		if c.totalBytes < 0 {
			c.totalBytes = 0
		}
		entry.evictPending = true
		if entry.pins == 0 {
			deletePath = entry.dirPath
		}
	}
	c.mu.Unlock()

	if deletePath != "" {
		_ = forceRemoveAll(deletePath)
	}
}

func (c *SnapshotCache) evictOverflowLocked(protectKeyHash string) {
	for c.totalBytes > c.maxBytes {
		var victim *snapshotEntry
		for elem := c.lru.Back(); elem != nil; elem = elem.Prev() {
			cand := elem.Value.(*snapshotEntry)
			if cand.keyHash == protectKeyHash {
				continue
			}
			victim = cand
			break
		}
		if victim == nil {
			break
		}
		delete(c.entries, victim.keyHash)
		if victim.elem != nil {
			c.lru.Remove(victim.elem)
			victim.elem = nil
		}
		c.totalBytes -= victim.totalBytes
		if c.totalBytes < 0 {
			c.totalBytes = 0
		}
		victim.evictPending = true
		if victim.pins == 0 {
			_ = forceRemoveAll(victim.dirPath)
		}
	}
}

func verifySQLiteHeader(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	buf := make([]byte, len(sqliteHeaderMagic))
	if _, err := io.ReadFull(f, buf); err != nil {
		return err
	}
	if !bytes.Equal(buf, sqliteHeaderMagic) {
		return errors.New("invalid SQLite3 file header")
	}
	return nil
}

func copyFileAndHash(srcPath, dstPath string, mode os.FileMode) (int64, string, error) {
	src, err := os.Open(srcPath)
	if err != nil {
		return 0, "", err
	}
	defer src.Close()

	dst, err := os.OpenFile(dstPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, mode)
	if err != nil {
		return 0, "", err
	}
	h := sha256.New()
	n, copyErr := io.Copy(io.MultiWriter(dst, h), src)
	closeErr := dst.Close()
	if copyErr != nil {
		_ = os.Remove(dstPath)
		return 0, "", copyErr
	}
	if closeErr != nil {
		_ = os.Remove(dstPath)
		return 0, "", closeErr
	}
	return n, hex.EncodeToString(h.Sum(nil)), nil
}

func cloneOrCopyAndVerify(srcPath, dstPath string, mode os.FileMode) (int64, string, error) {
	if cloned, err := tryReflinkFile(srcPath, dstPath, mode); err == nil && cloned {
		size, digest, hashErr := hashFile(dstPath)
		if hashErr != nil {
			_ = os.Remove(dstPath)
			return 0, "", hashErr
		}
		return size, digest, nil
	}
	return copyFileAndHash(srcPath, dstPath, mode)
}

func hashFile(path string) (int64, string, error) {
	f, err := os.Open(path)
	if err != nil {
		return 0, "", err
	}
	defer f.Close()
	h := sha256.New()
	n, err := io.Copy(h, f)
	if err != nil {
		return 0, "", err
	}
	return n, hex.EncodeToString(h.Sum(nil)), nil
}

func randomHex8() (string, error) {
	var b [8]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "", err
	}
	return hex.EncodeToString(b[:]), nil
}

func forceRemoveAll(path string) error {
	_ = filepath.WalkDir(path, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			_ = os.Chmod(p, 0o700)
		} else {
			_ = os.Chmod(p, 0o600)
		}
		return nil
	})
	return os.RemoveAll(path)
}
