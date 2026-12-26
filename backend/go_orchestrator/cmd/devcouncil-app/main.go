// Command devcouncil-app runs the hosted DevCouncil PR Gate GitHub App webhook
// server (pure Go stdlib, zero external dependencies).
//
// Secrets are read strictly from environment variables or mode-restricted key
// files (never from CLI argv):
//   - DEVCOUNCIL_WEBHOOK_SECRET:        GitHub App webhook HMAC-SHA256 secret
//   - GITPULSE_PR_GATE_APP_SECRET:      shared HMAC secret for gitpulse-relay /v1/pr-gate/app-authorize, /v1/pr-gate/autofix-intent, and review dispatch
//     (DEVCOUNCIL_RELAY_TOKEN is read when it is unset)
//   - DEVCOUNCIL_REVIEW_CALLBACK_SECRET: HMAC-SHA256 secret for verifying /callbacks/manvi-review completions
//   - DEVCOUNCIL_APP_PRIVATE_KEY_FILE:  path to PEM RSA private key (or --private-key-file)
//
// Relay egress: with --enable-autofix-intents, a relay URL and a relay secret,
// every failing pull_request gate also POSTs an HMAC-signed
// auto-fix intent (repository, PR number, head ref and SHAs, and up to 20
// blocking or hard-safety findings) to the relay's /v1/pr-gate/autofix-intent.
// The intent is scrubbed fail-closed first: if scrubbing fails nothing is sent.
// Delivery is best-effort. It starts after the Check Runs are published, is
// bounded at 10 seconds inside the --timeout job deadline, and its failure
// changes no Check Run. Without the flag nothing is sent.
//
// Credential isolation: devcouncil-app holds GitHub App signing keys and holds
// zero LLM provider credentials.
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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
)

type appConfig struct {
	listenAddr                 string
	appID                      string
	privateKeyFile             string
	githubAPIBase              string
	relayURL                   string
	repoCacheURL               string
	enableManviReview          bool
	relayReviewPath            string
	reviewCallbackURL          string
	reviewSignersFile          string
	reviewSliceBudget          int
	reviewDeadline             time.Duration
	devcouncilBin              string
	devmapBin                  string
	dcverifyBin                string
	dcredactBin                string
	buildIndex                 bool
	gateTimeout                time.Duration
	workers                    int
	queueCapacity              int
	rateLimitPerMinute         int
	cacheDir                   string
	maxCachedRepos             int
	cacheMaxBytes              int64
	snapshotCacheDir           string
	snapshotCacheMaxBytes      int64
	verdictCacheMaxEntries     int
	verdictCacheTTL            time.Duration
	enableInlineReviewComments bool
	enableAutoFixIntents       bool
}

func buildServerFromEnv(cfg appConfig) (*prgateapp.Server, error) {
	srv, _, err := buildServerAndCacheFromEnv(cfg)
	return srv, err
}

func buildServerAndCacheFromEnv(cfg appConfig) (*prgateapp.Server, *prgateapp.RepoCacheManager, error) {
	webhookSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_WEBHOOK_SECRET"))
	if webhookSecret == "" {
		return nil, nil, errors.New("DEVCOUNCIL_WEBHOOK_SECRET environment variable must be set (fail-closed)")
	}
	if strings.TrimSpace(cfg.appID) == "" {
		return nil, nil, errors.New("--app-id (or DEVCOUNCIL_APP_ID) is required")
	}
	keyFile := strings.TrimSpace(cfg.privateKeyFile)
	if keyFile == "" {
		return nil, nil, errors.New("--private-key-file (or DEVCOUNCIL_APP_PRIVATE_KEY_FILE) is required")
	}
	pemBytes, err := os.ReadFile(keyFile)
	if err != nil {
		return nil, nil, fmt.Errorf("read GitHub App private key file: %w", err)
	}
	privKey, err := prgateapp.ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		return nil, nil, err
	}

	ghClient := &prgateapp.HTTPGitHubClient{
		AppID:                      cfg.appID,
		PrivateKey:                 privKey,
		APIBase:                    cfg.githubAPIBase,
		EnableInlineReviewComments: cfg.enableInlineReviewComments,
	}

	var (
		entChecker  prgateapp.EntitlementChecker
		relaySecret string
		// notifier stays a nil interface unless it is fully configured:
		// NewServer wraps, and the job then calls, any non-nil value.
		// NewServer also puts cfg.Scrubber in front of it.
		notifier prgateapp.RelayNotifier
	)
	if strings.TrimSpace(cfg.relayURL) != "" {
		relaySecret = strings.TrimSpace(os.Getenv("GITPULSE_PR_GATE_APP_SECRET"))
		if relaySecret == "" {
			relaySecret = strings.TrimSpace(os.Getenv("DEVCOUNCIL_RELAY_TOKEN"))
		}
		entChecker = &prgateapp.RelayEntitlementClient{
			BaseURL:      strings.TrimSpace(cfg.relayURL),
			ServiceToken: relaySecret,
		}
		if cfg.enableAutoFixIntents && relaySecret != "" {
			notifier = &prgateapp.HTTPRelayNotifier{
				BaseURL:      strings.TrimSpace(cfg.relayURL),
				ServiceToken: relaySecret,
			}
		}
	}

	if cfg.enableAutoFixIntents && notifier == nil {
		return nil, nil, errors.New("--enable-autofix-intents requires --relay-url (or DEVCOUNCIL_RELAY_URL) and GITPULSE_PR_GATE_APP_SECRET (or DEVCOUNCIL_RELAY_TOKEN)")
	}

	for _, tool := range []struct{ flag, env, path string }{
		{"--devmap-bin", "DEVMAP_BIN", cfg.devmapBin},
		{"--dcverify-bin", "DCVERIFY_BIN", cfg.dcverifyBin},
		{"--dcredact-bin", "DCREDACT_BIN", cfg.dcredactBin},
	} {
		if err := prgateapp.CheckToolPath(tool.path); err != nil {
			return nil, nil, fmt.Errorf("%s (or %s): %w", tool.flag, tool.env, err)
		}
	}

	var scrubber *redact.Scrubber
	if bin := strings.TrimSpace(cfg.dcredactBin); bin != "" {
		scrubber = &redact.Scrubber{Client: redact.New(bin), RequireBinary: true}
	}

	var (
		reviewDispatcher     prgateapp.ReviewDispatcher
		reviewCallbackSecret string
		reviewSigners        dc.ReviewSigners
	)
	if cfg.enableManviReview {
		if strings.TrimSpace(cfg.relayURL) == "" {
			return nil, nil, errors.New("--enable-manvi-review requires --relay-url (or DEVCOUNCIL_RELAY_URL)")
		}
		if relaySecret == "" {
			return nil, nil, errors.New("--enable-manvi-review requires GITPULSE_PR_GATE_APP_SECRET (or DEVCOUNCIL_RELAY_TOKEN)")
		}
		if scrubber == nil || !scrubber.RequireBinary {
			return nil, nil, errors.New("--enable-manvi-review requires pinned --dcredact-bin (or DCREDACT_BIN) with fail-closed redaction")
		}
		reviewCallbackSecret = strings.TrimSpace(os.Getenv("DEVCOUNCIL_REVIEW_CALLBACK_SECRET"))
		if reviewCallbackSecret == "" {
			return nil, nil, errors.New("--enable-manvi-review requires DEVCOUNCIL_REVIEW_CALLBACK_SECRET environment variable")
		}
		signersPath := strings.TrimSpace(cfg.reviewSignersFile)
		if signersPath == "" {
			return nil, nil, errors.New("--enable-manvi-review requires --review-signers-file (or DEVCOUNCIL_REVIEW_SIGNERS_FILE)")
		}
		var signersErr error
		reviewSigners, signersErr = dc.LoadReviewSignersFile(signersPath)
		if signersErr != nil {
			return nil, nil, fmt.Errorf("load --review-signers-file %q: %w", signersPath, signersErr)
		}
		if reviewSigners.Count() == 0 {
			return nil, nil, fmt.Errorf("--review-signers-file %q defines no trusted review signing keys", signersPath)
		}
		reviewDispatcher = &prgateapp.HTTPRelayReviewDispatcher{
			BaseURL:      strings.TrimSpace(cfg.relayURL),
			EndpointPath: strings.TrimSpace(cfg.relayReviewPath),
			ServiceToken: relaySecret,
			Scrubber:     scrubber,
		}
	}

	var repoCache *prgateapp.RepoCacheManager
	if dir := strings.TrimSpace(cfg.cacheDir); dir != "" {
		var cacheErr error
		repoCache, cacheErr = prgateapp.NewRepoCacheManager(prgateapp.RepoCacheConfig{
			CacheRoot:  dir,
			MaxMirrors: cfg.maxCachedRepos,
			MaxBytes:   cfg.cacheMaxBytes,
		})
		if cacheErr != nil {
			return nil, nil, fmt.Errorf("configure --cache-dir %q: %w", dir, cacheErr)
		}
	}

	var snapshotCache *prgateapp.SnapshotCache
	if dir := strings.TrimSpace(cfg.snapshotCacheDir); dir != "" {
		sc, err := prgateapp.NewSnapshotCache(dir, cfg.snapshotCacheMaxBytes)
		if err != nil {
			return nil, nil, fmt.Errorf("initialize snapshot cache at %q: %w", dir, err)
		}
		snapshotCache = sc
	}

	verdictCache := prgateapp.NewVerdictCache(cfg.verdictCacheTTL, cfg.verdictCacheMaxEntries)

	runner := &prgateapp.CLIRunner{
		DevCouncilBin: cfg.devcouncilBin,
		DevMapBin:     cfg.devmapBin,
		DCVerifyBin:   cfg.dcverifyBin,
		DCRedactBin:   cfg.dcredactBin,
		BuildIndex:    cfg.buildIndex,
		Timeout:       cfg.gateTimeout,
		Cache:         repoCache,
		SnapshotCache: snapshotCache,
	}

	var repoCacheClient prgateapp.RepoCacheCheckoutLeaser
	repoCacheURL := strings.TrimSpace(cfg.repoCacheURL)
	repoCacheSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET"))
	if repoCacheURL != "" {
		if repoCacheSecret == "" {
			return nil, nil, errors.New("--repo-cache-url requires DEVCOUNCIL_REPOCACHE_INGRESS_SECRET environment variable (fail-closed)")
		}
		repoCacheClient = &repocache.HTTPClient{
			BaseURL:       repoCacheURL,
			IngressSecret: repoCacheSecret,
		}
	} else if repoCacheSecret != "" {
		return nil, nil, errors.New("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET is set without --repo-cache-url (or DEVCOUNCIL_REPOCACHE_URL)")
	}

	return prgateapp.NewServer(prgateapp.ServerConfig{
		WebhookSecret:              webhookSecret,
		GitHub:                     ghClient,
		Entitlements:               entChecker,
		Runner:                     runner,
		Notifier:                   notifier,
		ReviewDispatcher:           reviewDispatcher,
		RepoCache:                  repoCacheClient,
		ReviewCallbackSecret:       reviewCallbackSecret,
		ReviewCallbackURL:          strings.TrimSpace(cfg.reviewCallbackURL),
		ReviewSigners:              reviewSigners,
		ReviewSliceBudget:          cfg.reviewSliceBudget,
		ReviewDeadline:             cfg.reviewDeadline,
		Scrubber:                   scrubber,
		Verdicts:                   verdictCache,
		WorkerCount:                cfg.workers,
		QueueCapacity:              cfg.queueCapacity,
		JobTimeout:                 cfg.gateTimeout,
		RateLimitPerMinute:         cfg.rateLimitPerMinute,
		EnableInlineReviewComments: cfg.enableInlineReviewComments,
	}), repoCache, nil
}

func run(args []string) int {
	fs := flag.NewFlagSet("devcouncil-app", flag.ContinueOnError)
	cfg := appConfig{}
	fs.StringVar(&cfg.listenAddr, "listen", envOr("DEVCOUNCIL_APP_LISTEN", "127.0.0.1:8080"), "HTTP listen address")
	fs.StringVar(&cfg.appID, "app-id", os.Getenv("DEVCOUNCIL_APP_ID"), "GitHub App ID")
	fs.StringVar(&cfg.privateKeyFile, "private-key-file", os.Getenv("DEVCOUNCIL_APP_PRIVATE_KEY_FILE"), "Path to GitHub App RSA private key PEM file")
	fs.StringVar(&cfg.githubAPIBase, "github-api-base", envOr("DEVCOUNCIL_GITHUB_API_BASE", prgateapp.DefaultGitHubAPIBase), "GitHub REST API base URL")
	fs.StringVar(&cfg.relayURL, "relay-url", os.Getenv("DEVCOUNCIL_RELAY_URL"), "GitPulse Relay base URL for private-repo entitlement enforcement; with a relay secret set, failing pull_request gates also POST a scrubbed auto-fix intent to it")
	fs.StringVar(&cfg.repoCacheURL, "repo-cache-url", os.Getenv("DEVCOUNCIL_REPOCACHE_URL"), "Optional sandboxed repo-cache service base URL for minting worker checkout leases")
	fs.BoolVar(&cfg.enableManviReview, "enable-manvi-review", envBoolOr("DEVCOUNCIL_ENABLE_MANVI_REVIEW", false), "Enable metered Manvi work.review.pr dispatch via gitpulse-relay")
	fs.StringVar(&cfg.relayReviewPath, "relay-review-path", envOr("DEVCOUNCIL_RELAY_REVIEW_PATH", prgateapp.DefaultReviewDispatchPath), "GitPulse Relay endpoint path for metered Manvi PR review dispatch")
	fs.StringVar(&cfg.reviewCallbackURL, "review-callback-url", os.Getenv("DEVCOUNCIL_REVIEW_CALLBACK_URL"), "Optional callback URL for gitpulse-relay review completions")
	fs.StringVar(&cfg.reviewSignersFile, "review-signers-file", os.Getenv("DEVCOUNCIL_REVIEW_SIGNERS_FILE"), "Path to JSON file of trusted Ed25519 public keys for verifying dc.ReviewRecord attestations")
	fs.IntVar(&cfg.reviewSliceBudget, "review-slice-budget", envIntOr("DEVCOUNCIL_REVIEW_SLICE_BUDGET", prgateapp.DefaultReviewSliceBudget), "Token budget for InternalReviewSlice built via devmap slice-pr")
	fs.DurationVar(&cfg.reviewDeadline, "review-deadline", envDurationOr("DEVCOUNCIL_REVIEW_DEADLINE", prgateapp.DefaultReviewDeadline), "How long a dispatched Manvi review may take before its check is completed as a failure; must exceed the worker's own timeout plus time in the relay's queue")
	fs.StringVar(&cfg.devcouncilBin, "devcouncil-bin", os.Getenv("DEVCOUNCIL_BIN"), "Deprecated (ignored): PR gate now executes in-process")
	fs.StringVar(&cfg.devmapBin, "devmap-bin", os.Getenv("DEVMAP_BIN"), "Absolute path to pinned devmap binary, or a bare name on PATH")
	fs.StringVar(&cfg.dcverifyBin, "dcverify-bin", os.Getenv("DCVERIFY_BIN"), "Absolute path to pinned dcverify binary, or a bare name on PATH")
	fs.StringVar(&cfg.dcredactBin, "dcredact-bin", os.Getenv("DCREDACT_BIN"), "Optional absolute path to pinned dcredact binary, or a bare name on PATH")
	fs.BoolVar(&cfg.buildIndex, "build-index", true, "Run devmap build before blast")
	fs.DurationVar(&cfg.gateTimeout, "timeout", 5*time.Minute, "Per-PR background verification timeout")
	fs.IntVar(&cfg.workers, "workers", prgateapp.DefaultWorkerCount, "Bounded concurrent PR Gate worker count")
	fs.IntVar(&cfg.queueCapacity, "queue-capacity", prgateapp.DefaultQueueCapacity, "Bounded pending webhook queue capacity")
	fs.IntVar(&cfg.rateLimitPerMinute, "rate-limit-per-minute", prgateapp.DefaultRateLimitPerMinute, "Per-installation/repo webhook rate limit per minute")
	var deprecatedMaxBaseSnapshots int
	fs.StringVar(&cfg.cacheDir, "cache-dir", os.Getenv("DEVCOUNCIL_APP_CACHE_DIR"), "Persistent cache root directory for warm per-repo bare git mirrors")
	fs.IntVar(&cfg.maxCachedRepos, "max-cached-repos", prgateapp.DefaultMaxCachedMirrors, "Maximum warm per-repository git mirrors retained under --cache-dir (LRU)")
	fs.IntVar(&deprecatedMaxBaseSnapshots, "max-base-snapshots", 0, "Deprecated (ignored): BaseSHA snapshots are now governed by --snapshot-cache-max-bytes")
	fs.Int64Var(&cfg.cacheMaxBytes, "cache-max-bytes", envInt64Or("DEVCOUNCIL_APP_CACHE_MAX_BYTES", prgateapp.DefaultCacheMaxBytes), "Maximum disk budget in bytes across all warm bare git mirrors under --cache-dir")
	fs.StringVar(&cfg.snapshotCacheDir, "snapshot-cache-dir", os.Getenv("DEVCOUNCIL_SNAPSHOT_CACHE_DIR"), "Optional directory for read-only standalone BaseSHA devmap.sqlite snapshot cache")
	fs.Int64Var(&cfg.snapshotCacheMaxBytes, "snapshot-cache-max-bytes", envInt64Or("DEVCOUNCIL_SNAPSHOT_CACHE_MAX_BYTES", prgateapp.DefaultSnapshotCacheMaxBytes), "Maximum disk budget in bytes for the BaseSHA snapshot LRU cache")
	fs.IntVar(&cfg.verdictCacheMaxEntries, "verdict-cache-max-entries", envIntOr("DEVCOUNCIL_VERDICT_CACHE_MAX_ENTRIES", prgateapp.DefaultVerdictMaxEntries), "Maximum entries in the in-memory PR Gate verdict cache")
	fs.DurationVar(&cfg.verdictCacheTTL, "verdict-cache-ttl", envDurationOr("DEVCOUNCIL_VERDICT_CACHE_TTL", prgateapp.DefaultVerdictTTL), "TTL for cached deterministic PR Gate verdicts")
	fs.BoolVar(&cfg.enableAutoFixIntents, "enable-autofix-intents", envBoolOr("DEVCOUNCIL_ENABLE_AUTOFIX_INTENTS", false), "Opt in to POSTing a signed, scrubbed auto-fix intent to the relay for each failing pull_request gate (requires --relay-url and a relay secret)")
	fs.BoolVar(&cfg.enableInlineReviewComments, "enable-inline-review-comments", false, "Opt in to native GitHub Pull Request Reviews (requests pull_requests: write; default false uses Check Run annotations)")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 64
	}

	srv, repoCache, err := buildServerAndCacheFromEnv(cfg)
	if err != nil {
		fmt.Fprintf(os.Stderr, "devcouncil-app: %v\n", err)
		return 2
	}

	// Webhook handlers return 202 Accepted immediately; short HTTP write timeout
	// protects against slowloris while background workers run up to gateTimeout.
	httpSrv := &http.Server{
		Addr:              cfg.listenAddr,
		Handler:           srv.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       15 * time.Second,
		WriteTimeout:      15 * time.Second,
		IdleTimeout:       60 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	if repoCache != nil {
		repoCache.StartJanitor(ctx, prgateapp.DefaultCacheJanitorInterval)
	}

	errCh := make(chan error, 1)
	go func() {
		fmt.Fprintf(os.Stderr, "devcouncil-app: listening on %s\n", cfg.listenAddr)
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
		_ = srv.Shutdown(shutCtx)
		return 0
	case err := <-errCh:
		_ = srv.Shutdown(context.Background())
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-app: server error: %v\n", err)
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

func envBoolOr(key string, fallback bool) bool {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		if b, err := strconv.ParseBool(v); err == nil {
			return b
		}
	}
	return fallback
}

func envIntOr(key string, fallback int) int {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		if n, err := strconv.Atoi(v); err == nil && n > 0 {
			return n
		}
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

func envDurationOr(key string, fallback time.Duration) time.Duration {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		if d, err := time.ParseDuration(v); err == nil && d > 0 {
			return d
		}
	}
	return fallback
}

func main() {
	os.Exit(run(os.Args[1:]))
}
