package repocache

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func makeValidStoreDir(t *testing.T, extra map[string][]byte) string {
	t.Helper()
	dir := t.TempDir()
	dbBytes := append(append([]byte(nil), sqliteHeaderMagic...), []byte("snapshot-db-body")...)
	if err := os.WriteFile(filepath.Join(dir, SnapshotStoreFileName), dbBytes, 0o600); err != nil {
		t.Fatalf("write devmap.sqlite: %v", err)
	}
	for name, body := range extra {
		if err := os.WriteFile(filepath.Join(dir, name), body, 0o600); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
	}
	return dir
}

func TestSnapshotCachePutWithDeclaredManifestAndRestore(t *testing.T) {
	cache, err := NewSnapshotCache(t.TempDir(), 16<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	key := SnapshotKey{
		InstallationID: 101,
		Owner:          "acme",
		Repo:           "manifest-driven",
		BaseSHA:        strings.Repeat("a", 40),
		DevMapVersion:  "0.2.5",
		SchemaVersion:  45,
	}
	sidecarBytes := []byte("zstd-resolver-snapshot-payload")
	futureSidecarBytes := []byte("future-rust-sidecar-payload")
	srcDir := makeValidStoreDir(t, map[string][]byte{
		SnapshotResolverSidecarFileName: sidecarBytes,
		"future-index.bin.zst":          futureSidecarBytes,
		"undeclared-temp.bin":           []byte("should-not-be-staged"),
	})

	declared := []string{
		SnapshotStoreFileName,
		SnapshotResolverSidecarFileName,
		"future-index.bin.zst",
		"optional-missing.sidecar",
	}
	if err := cache.Put(key, srcDir, declared...); err != nil {
		t.Fatalf("Put with declared manifest: %v", err)
	}

	snapDir, ok := cache.SnapshotDir(key)
	if !ok {
		t.Fatalf("expected SnapshotDir to find published key")
	}
	rawManifest, err := os.ReadFile(filepath.Join(snapDir, SnapshotManifestFileName))
	if err != nil {
		t.Fatalf("read manifest.json: %v", err)
	}
	var manifest snapshotManifest
	if err := json.Unmarshal(rawManifest, &manifest); err != nil {
		t.Fatalf("unmarshal manifest.json: %v", err)
	}
	if manifest.FormatVersion != snapshotManifestFormatVersion {
		t.Fatalf("manifest.FormatVersion = %d, want %d", manifest.FormatVersion, snapshotManifestFormatVersion)
	}
	recorded := make(map[string]snapshotFileMeta, len(manifest.Files))
	for _, fm := range manifest.Files {
		recorded[fm.Name] = fm
	}
	for _, want := range []string{SnapshotStoreFileName, SnapshotResolverSidecarFileName, "future-index.bin.zst"} {
		if _, exists := recorded[want]; !exists {
			t.Fatalf("manifest missing declared file %q: %+v", want, manifest.Files)
		}
	}
	if _, exists := recorded["undeclared-temp.bin"]; exists {
		t.Fatalf("manifest unexpectedly included undeclared file: %+v", manifest.Files)
	}

	dstDir := filepath.Join(t.TempDir(), "restored")
	restored, err := cache.Restore(key, dstDir)
	if err != nil || !restored {
		t.Fatalf("Restore = (%v, %v), want (true, nil)", restored, err)
	}
	gotSidecar, err := os.ReadFile(filepath.Join(dstDir, SnapshotResolverSidecarFileName))
	if err != nil || !bytes.Equal(gotSidecar, sidecarBytes) {
		t.Fatalf("restored %s = (%q, %v), want %q", SnapshotResolverSidecarFileName, gotSidecar, err, sidecarBytes)
	}
	gotFuture, err := os.ReadFile(filepath.Join(dstDir, "future-index.bin.zst"))
	if err != nil || !bytes.Equal(gotFuture, futureSidecarBytes) {
		t.Fatalf("restored future-index.bin.zst = (%q, %v), want %q", gotFuture, err, futureSidecarBytes)
	}

	// Tamper with resolver-snapshot.bin.zst in cache -> Restore must fail closed and evict.
	cachedSidecar := filepath.Join(snapDir, SnapshotResolverSidecarFileName)
	if err := os.Chmod(cachedSidecar, 0o600); err != nil {
		t.Fatalf("chmod cached sidecar: %v", err)
	}
	if err := os.WriteFile(cachedSidecar, []byte("corrupted"), 0o444); err != nil {
		t.Fatalf("tamper cached sidecar: %v", err)
	}
	tamperedDst := filepath.Join(t.TempDir(), "tampered-dst")
	if ok, err := cache.Restore(key, tamperedDst); ok || err == nil {
		t.Fatalf("expected fail-closed Restore on tampered sidecar, got (%v, %v)", ok, err)
	}
	if cache.Len() != 0 {
		t.Fatalf("expected tampered entry to be evicted, Len() = %d", cache.Len())
	}
}

func TestSnapshotCachePutRejectsTraversalAndSymlinks(t *testing.T) {
	cacheDir := t.TempDir()
	cache, err := NewSnapshotCache(cacheDir, 16<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	key := SnapshotKey{
		InstallationID: 102,
		Owner:          "acme",
		Repo:           "security",
		BaseSHA:        strings.Repeat("b", 40),
		DevMapVersion:  "0.2.5",
		SchemaVersion:  45,
	}
	srcDir := makeValidStoreDir(t, nil)

	badNames := []string{
		"",
		".",
		"..",
		"../secret.txt",
		"sub/file.bin",
		`sub\file.bin`,
		"foo..bar",
	}
	for _, bad := range badNames {
		if err := cache.Put(key, srcDir, SnapshotStoreFileName, bad); err == nil {
			t.Fatalf("Put unexpectedly accepted invalid manifest entry %q", bad)
		}
	}

	// Symlink target for a declared sidecar must be rejected before staging.
	secretPath := filepath.Join(t.TempDir(), "secret.txt")
	if err := os.WriteFile(secretPath, []byte("top-secret"), 0o600); err != nil {
		t.Fatalf("write secret: %v", err)
	}
	symlinkDir := makeValidStoreDir(t, nil)
	if err := os.Symlink(secretPath, filepath.Join(symlinkDir, SnapshotResolverSidecarFileName)); err != nil {
		t.Fatalf("symlink sidecar: %v", err)
	}
	if err := cache.Put(key, symlinkDir, SnapshotStoreFileName, SnapshotResolverSidecarFileName); err == nil {
		t.Fatalf("Put unexpectedly accepted symlinked sidecar")
	}

	// Directory in place of a declared sidecar must be rejected before staging.
	dirSidecarSrc := makeValidStoreDir(t, nil)
	if err := os.Mkdir(filepath.Join(dirSidecarSrc, SnapshotResolverSidecarFileName), 0o700); err != nil {
		t.Fatalf("mkdir sidecar: %v", err)
	}
	if err := cache.Put(key, dirSidecarSrc, SnapshotStoreFileName, SnapshotResolverSidecarFileName); err == nil {
		t.Fatalf("Put unexpectedly accepted directory sidecar")
	}

	if cache.Len() != 0 {
		t.Fatalf("expected 0 cached entries after rejected Puts, got %d", cache.Len())
	}
	entries, err := os.ReadDir(filepath.Join(cacheDir, "snapshots"))
	if err != nil {
		t.Fatalf("ReadDir snapshots: %v", err)
	}
	if len(entries) != 0 {
		t.Fatalf("expected no staged or published dirs after rejected Puts, found %d", len(entries))
	}
}

func TestSnapshotCacheReloadDiscardsPreFixV1Entries(t *testing.T) {
	cacheDir := t.TempDir()
	snapshotsDir := filepath.Join(cacheDir, "snapshots")
	if err := os.MkdirAll(snapshotsDir, 0o700); err != nil {
		t.Fatalf("mkdir snapshots: %v", err)
	}
	key := SnapshotKey{
		InstallationID: 103,
		Owner:          "acme",
		Repo:           "rollout",
		BaseSHA:        strings.Repeat("c", 40),
		DevMapVersion:  "0.2.5",
		SchemaVersion:  45,
	}
	n := key.normalize()
	h := sha256.New()
	fmt.Fprintf(h, "snapshot-v1\x00%d\x00%s\x00%s\x00%s\x00%s\x00%d",
		n.InstallationID, n.Owner, n.Repo, n.BaseSHA, n.DevMapVersion, n.SchemaVersion)
	v1Hash := hex.EncodeToString(h.Sum(nil))
	if v1Hash == key.Hash() {
		t.Fatalf("expected bumped key hash to differ from snapshot-v1 hash")
	}

	v1Dir := filepath.Join(snapshotsDir, v1Hash)
	if err := os.MkdirAll(v1Dir, 0o700); err != nil {
		t.Fatalf("mkdir v1Dir: %v", err)
	}
	v1Manifest, err := json.Marshal(snapshotManifest{
		FormatVersion:  1,
		Key:            n,
		KeyHash:        v1Hash,
		TotalBytes:     128,
		CreatedAt:      time.Now().UTC(),
		LastAccessedAt: time.Now().UTC(),
		Files: []snapshotFileMeta{{
			Name:   SnapshotStoreFileName,
			Size:   16,
			SHA256: strings.Repeat("0", 64),
		}},
	})
	if err != nil {
		t.Fatalf("marshal v1 manifest: %v", err)
	}
	if err := os.WriteFile(filepath.Join(v1Dir, SnapshotManifestFileName), v1Manifest, 0o444); err != nil {
		t.Fatalf("write v1 manifest: %v", err)
	}

	cache, err := NewSnapshotCache(cacheDir, 16<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	if cache.Len() != 0 {
		t.Fatalf("expected pre-fix v1 entry to be bypassed on load, got Len()=%d", cache.Len())
	}
	if _, statErr := os.Stat(v1Dir); !os.IsNotExist(statErr) {
		t.Fatalf("expected pre-fix v1 dir to be cleaned up, statErr=%v", statErr)
	}
}

func TestExportCheckoutArchiveIncludesResolverSnapshotSidecar(t *testing.T) {
	srcRepo, baseSHA, headSHA := initTestGitRepo(t)
	gitSrv, _, cloneURL := startLocalGitHTTPServer(t, srcRepo, "")
	defer gitSrv.Close()
	mirrors, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	snapshots, err := NewSnapshotCache(t.TempDir(), 64<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	sidecarPayload := []byte("resolver-snapshot-for-worker")
	snapSrc := makeValidStoreDir(t, map[string][]byte{
		SnapshotResolverSidecarFileName: sidecarPayload,
	})
	snapKey := SnapshotKey{
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "worker-export",
		BaseSHA:        baseSHA,
		DevMapVersion:  "0.2.5",
		SchemaVersion:  45,
	}
	if err := snapshots.Put(snapKey, snapSrc, DefaultSnapshotFiles()...); err != nil {
		t.Fatalf("SnapshotCache.Put: %v", err)
	}

	ctx := context.Background()
	if err := mirrors.SyncMirror(ctx, SyncMirrorParams{
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "worker-export",
		CloneURL:       cloneURL,
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}); err != nil {
		t.Fatalf("SyncMirror: %v", err)
	}
	var archive bytes.Buffer
	if err := mirrors.ExportCheckoutArchive(ctx, &archive, 88, "acme", "worker-export", baseSHA, headSHA, snapshots, &snapKey); err != nil {
		t.Fatalf("ExportCheckoutArchive: %v", err)
	}

	gz, err := gzip.NewReader(&archive)
	if err != nil {
		t.Fatalf("gzip reader: %v", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	found := make(map[string][]byte)
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			t.Fatalf("tar next: %v", err)
		}
		if hdr.Typeflag == tar.TypeReg {
			body, err := io.ReadAll(tr)
			if err != nil {
				t.Fatalf("read tar entry %s: %v", hdr.Name, err)
			}
			found[hdr.Name] = body
		}
	}
	if _, ok := found[".devcouncil/"+SnapshotStoreFileName]; !ok {
		t.Fatalf("exported archive missing .devcouncil/%s", SnapshotStoreFileName)
	}
	gotSidecar, ok := found[".devcouncil/"+SnapshotResolverSidecarFileName]
	if !ok {
		t.Fatalf("exported archive missing .devcouncil/%s", SnapshotResolverSidecarFileName)
	}
	if !bytes.Equal(gotSidecar, sidecarPayload) {
		t.Fatalf("exported sidecar mismatch: got %q, want %q", gotSidecar, sidecarPayload)
	}
}

func TestEmbedSnapshotOmitsWhatAWorkerCouldNotRedeem(t *testing.T) {
	cache, err := NewSnapshotCache(t.TempDir(), 16<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}
	key := SnapshotKey{
		InstallationID: 102,
		Owner:          "acme",
		Repo:           "embed",
		BaseSHA:        strings.Repeat("b", 40),
		DevMapVersion:  "0.2.5",
		SchemaVersion:  45,
	}
	if err := cache.Put(key, makeValidStoreDir(t, nil)); err != nil {
		t.Fatalf("Put: %v", err)
	}
	// A checkout that tracks its own file beside the snapshot.
	checkout := func() (string, string) {
		store := filepath.Join(t.TempDir(), snapshotStoreDir)
		if err := os.MkdirAll(store, 0o700); err != nil {
			t.Fatal(err)
		}
		tracked := filepath.Join(store, "boundaries.toml")
		if err := os.WriteFile(tracked, []byte("tracked\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		return store, tracked
	}

	for _, tc := range []struct {
		limit    int64
		embedded bool
	}{
		{limit: 1 << 20, embedded: true},
		{limit: 4, embedded: false},
		// The snapshot fits, but not beside the 8 bytes the repository tracks.
		{limit: 36, embedded: false},
	} {
		store, tracked := checkout()
		embedSnapshot(cache, key, filepath.Join(t.TempDir(), "restore"), store, tc.limit)
		_, err := os.Stat(filepath.Join(store, SnapshotStoreFileName))
		if (err == nil) != tc.embedded {
			t.Fatalf("limit %d: embedded = %v, want %v", tc.limit, err == nil, tc.embedded)
		}
		if _, err := os.Stat(tracked); err != nil {
			t.Fatalf("limit %d: tracked file removed: %v", tc.limit, err)
		}
	}
}
