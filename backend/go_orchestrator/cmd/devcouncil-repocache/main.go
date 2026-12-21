// Command devcouncil-repocache runs the sandboxed repository mirror and
// BaseSHA DevMap snapshot cache service shared by `devcouncil-app` and
// stateless `manvi-review-worker` processes.
//
// Secrets are read strictly from environment variables (never CLI argv):
//   - DEVCOUNCIL_REPOCACHE_INGRESS_SECRET: HMAC-SHA256 secret shared with devcouncil-app
//   - DEVCOUNCIL_REPOCACHE_WORKER_SECRET:  HMAC-SHA256 secret shared with manvi-review-worker
//   - DEVCOUNCIL_REPOCACHE_LEASE_SECRET:   HMAC-SHA256 secret signing/verifying checkout lease tokens
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"net/http"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
)

type repoCacheCLIConfig struct {
	listenAddr            string
	cacheDir              string
	maxCachedRepos        int
	cacheMaxBytes         int64
	snapshotCacheDir      string
	snapshotCacheMaxBytes int64
}

func buildServiceFromEnv(cfg repoCacheCLIConfig, getenv func(string) string) (*repocache.Service, *repocache.RepoCacheManager, error) {
	if getenv == nil {
		getenv = os.Getenv
	}
	ingressSecret := strings.TrimSpace(getenv("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET"))
	if ingressSecret == "" {
		return nil, nil, errors.New("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET environment variable must be set (fail-closed)")
	}
	workerSecret := strings.TrimSpace(getenv("DEVCOUNCIL_REPOCACHE_WORKER_SECRET"))
	if workerSecret == "" {
		return nil, nil, errors.New("DEVCOUNCIL_REPOCACHE_WORKER_SECRET environment variable must be set (fail-closed)")
	}
	leaseSecret := strings.TrimSpace(getenv("DEVCOUNCIL_REPOCACHE_LEASE_SECRET"))
	if leaseSecret == "" {
		return nil, nil, errors.New("DEVCOUNCIL_REPOCACHE_LEASE_SECRET environment variable must be set (fail-closed)")
	}
	if strings.TrimSpace(cfg.cacheDir) == "" {
		return nil, nil, errors.New("--cache-dir (or DEVCOUNCIL_REPOCACHE_DIR) is required")
	}

	mirrors, err := repocache.NewRepoCacheManager(repocache.RepoCacheConfig{
		CacheRoot:  strings.TrimSpace(cfg.cacheDir),
		MaxMirrors: cfg.maxCachedRepos,
		MaxBytes:   cfg.cacheMaxBytes,
	})
	if err != nil {
		return nil, nil, fmt.Errorf("initialize mirror cache: %w", err)
	}

	var snapshots *repocache.SnapshotCache
	if snapDir := strings.TrimSpace(cfg.snapshotCacheDir); snapDir != "" {
		sc, err := repocache.NewSnapshotCache(snapDir, cfg.snapshotCacheMaxBytes)
		if err != nil {
			return nil, nil, fmt.Errorf("initialize snapshot cache: %w", err)
		}
		snapshots = sc
	}

	svc, err := repocache.NewService(repocache.ServiceConfig{
		Mirrors:       mirrors,
		Snapshots:     snapshots,
		IngressSecret: ingressSecret,
		WorkerSecret:  workerSecret,
		LeaseSecret:   leaseSecret,
	})
	if err != nil {
		return nil, nil, err
	}
	return svc, mirrors, nil
}

func run(args []string) int {
	fs := flag.NewFlagSet("devcouncil-repocache", flag.ContinueOnError)
	cfg := repoCacheCLIConfig{}
	fs.StringVar(&cfg.listenAddr, "listen", envOr("DEVCOUNCIL_REPOCACHE_LISTEN", "127.0.0.1:8081"), "HTTP listen address")
	fs.StringVar(&cfg.cacheDir, "cache-dir", os.Getenv("DEVCOUNCIL_REPOCACHE_DIR"), "Persistent cache root directory for warm per-repo bare git mirrors")
	fs.IntVar(&cfg.maxCachedRepos, "max-cached-repos", repocache.DefaultMaxCachedMirrors, "Maximum warm per-repository git mirrors retained under --cache-dir (LRU)")
	fs.Int64Var(&cfg.cacheMaxBytes, "cache-max-bytes", envInt64Or("DEVCOUNCIL_REPOCACHE_MAX_BYTES", repocache.DefaultCacheMaxBytes), "Maximum disk budget in bytes across all warm bare git mirrors")
	fs.StringVar(&cfg.snapshotCacheDir, "snapshot-cache-dir", os.Getenv("DEVCOUNCIL_SNAPSHOT_CACHE_DIR"), "Optional directory for read-only standalone BaseSHA devmap.sqlite snapshot cache")
	fs.Int64Var(&cfg.snapshotCacheMaxBytes, "snapshot-cache-max-bytes", envInt64Or("DEVCOUNCIL_SNAPSHOT_CACHE_MAX_BYTES", repocache.DefaultSnapshotCacheMaxBytes), "Maximum disk budget in bytes for the BaseSHA snapshot LRU cache")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 64
	}

	svc, mirrors, err := buildServiceFromEnv(cfg, os.Getenv)
	if err != nil {
		fmt.Fprintf(os.Stderr, "devcouncil-repocache: %v\n", err)
		return 2
	}

	httpSrv := &http.Server{
		Addr:              cfg.listenAddr,
		Handler:           svc.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       30 * time.Second,
		WriteTimeout:      3 * time.Minute,
		IdleTimeout:       60 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	mirrors.StartJanitor(ctx, repocache.DefaultCacheJanitorInterval)

	errCh := make(chan error, 1)
	go func() {
		fmt.Fprintf(os.Stderr, "devcouncil-repocache: listening on %s\n", cfg.listenAddr)
		if err := httpSrv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			errCh <- err
		}
		close(errCh)
	}()

	select {
	case <-ctx.Done():
		shutCtx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		_ = httpSrv.Shutdown(shutCtx)
		return 0
	case err := <-errCh:
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-repocache: server error: %v\n", err)
			return 1
		}
		return 0
	}
}

func envOr(key, fallback string) string {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		return v
	}
	return fallback
}

func envInt64Or(key string, fallback int64) int64 {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		if n, err := strconv.ParseInt(v, 10, 64); err == nil && n > 0 {
			return n
		}
	}
	return fallback
}

func main() {
	os.Exit(run(os.Args[1:]))
}
