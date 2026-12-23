package prgateapp

import (
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
)

const (
	// DefaultSnapshotCacheMaxBytes is the default on-disk LRU disk budget (2 GiB)
	// for cached read-only standalone BaseSHA devmap.sqlite snapshots.
	DefaultSnapshotCacheMaxBytes = repocache.DefaultSnapshotCacheMaxBytes

	snapshotStoreFileName           = repocache.SnapshotStoreFileName
	snapshotResolverStateFileName   = repocache.SnapshotResolverStateFileName
	snapshotResolverSidecarFileName = repocache.SnapshotResolverSidecarFileName
	snapshotArchiveFileName         = repocache.SnapshotArchiveFileName
	snapshotManifestFileName        = repocache.SnapshotManifestFileName
)

// ErrSnapshotTooLarge aliases repocache.ErrSnapshotTooLarge.
var ErrSnapshotTooLarge = repocache.ErrSnapshotTooLarge

var sqliteHeaderMagic = []byte("SQLite format 3\x00")

// SnapshotKey aliases repocache.SnapshotKey.
type SnapshotKey = repocache.SnapshotKey

// SnapshotCache aliases repocache.SnapshotCache.
type SnapshotCache = repocache.SnapshotCache

// NewSnapshotCache delegates to repocache.NewSnapshotCache.
func NewSnapshotCache(rootDir string, maxBytes int64) (*SnapshotCache, error) {
	return repocache.NewSnapshotCache(rootDir, maxBytes)
}

func forceRemoveAll(path string) error {
	return repocache.ForceRemoveAll(path)
}
