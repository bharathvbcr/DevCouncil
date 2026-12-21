package prgateapp

import (
	"os"
	"path/filepath"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
)

const (
	// DefaultMaxCachedMirrors caps the number of warm per-repo git mirrors kept on disk.
	DefaultMaxCachedMirrors = repocache.DefaultMaxCachedMirrors
	// DefaultCacheMaxBytes caps total disk usage across all warm bare git mirrors
	// under CacheRoot (16 GiB).
	DefaultCacheMaxBytes = repocache.DefaultCacheMaxBytes
	// DefaultCacheJanitorInterval is the background cadence for RepoCacheManager.StartJanitor.
	DefaultCacheJanitorInterval = repocache.DefaultCacheJanitorInterval
)

// RepoCacheConfig aliases repocache.RepoCacheConfig.
type RepoCacheConfig = repocache.RepoCacheConfig

// RepoCacheManager aliases repocache.RepoCacheManager.
type RepoCacheManager = repocache.RepoCacheManager

type repoLease = repocache.RepoLease

// NewRepoCacheManager delegates to repocache.NewRepoCacheManager.
func NewRepoCacheManager(cfg RepoCacheConfig) (*RepoCacheManager, error) {
	return repocache.NewRepoCacheManager(cfg)
}

func repoTenantKey(installationID int64, owner, repo string) string {
	return repocache.TenantKey(installationID, owner, repo)
}

func removeAllWritable(root string) {
	_ = repocache.ForceRemoveAll(root)
}

func dirSizeBytes(root string) int64 {
	var total int64
	_ = filepath.Walk(root, func(_ string, info os.FileInfo, err error) error {
		if err != nil || info == nil {
			return nil
		}
		if info.Mode().IsRegular() {
			total += info.Size()
		}
		return nil
	})
	return total
}
