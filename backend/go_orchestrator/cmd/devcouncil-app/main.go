// Command devcouncil-app runs the hosted DevCouncil PR Gate GitHub App
// control plane (pure Go stdlib, zero external dependencies).
//
// Roles (--role):
//   - all (default): runs ingress, review workers, and publisher in-process
//   - ingress:       verifies webhooks, deduplicates deliveries durably, enqueues jobs (ZERO App private key)
//   - worker:        claims durable jobs, runs pr-gate + manvi serve (ZERO App private key)
//   - publisher:     sole holder of GitHub App RSA private key; verifies Ed25519 + scrubs egress
//
// Secrets are read strictly from environment variables or mode-restricted key
// files (never from CLI argv):
//   - DEVCOUNCIL_WEBHOOK_SECRET:        GitHub App webhook HMAC-SHA256 secret (ingress / all)
//   - GITPULSE_PR_GATE_APP_SECRET:      shared HMAC secret for gitpulse-relay (worker / all)
//   - DEVCOUNCIL_PUBLISHER_SECRET:      shared HMAC secret for worker -> publisher RPC (worker / publisher)
//   - DEVCOUNCIL_APP_PRIVATE_KEY_FILE:  path to PEM RSA private key (publisher / all ONLY)
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
)

type appConfig struct {
	role               string
	listenAddr         string
	storeFile          string
	publisherURL       string
	appID              string
	privateKeyFile     string
	reviewSignersFile  string
	githubAPIBase      string
	relayURL           string
	devcouncilBin      string
	devmapBin          string
	dcverifyBin        string
	dcredactBin        string
	manviBin           string
	buildIndex         bool
	gateTimeout        time.Duration
	workers            int
	batchWorkers       int
	queueCapacity      int
	rateLimitPerMinute int
}

func loadScrubber(dcredactBin string) (*redact.Scrubber, error) {
	if bin := strings.TrimSpace(dcredactBin); bin != "" {
		info, err := os.Stat(bin)
		if err != nil || info.IsDir() {
			return nil, fmt.Errorf("resolve --dcredact-bin %q: executable not found", bin)
		}
		return &redact.Scrubber{Client: redact.New(bin), RequireBinary: true}, nil
	}
	return nil, nil
}

func loadTrustedSigners(signersFile string) (dc.ReviewSigners, error) {
	if p := strings.TrimSpace(signersFile); p != "" {
		return dc.LoadReviewSignersFile(p)
	}
	return dc.ReviewSigners{}, nil
}

func buildServerFromEnv(cfg appConfig) (*prgateapp.Server, error) {
	webhookSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_WEBHOOK_SECRET"))
	if webhookSecret == "" {
		return nil, errors.New("DEVCOUNCIL_WEBHOOK_SECRET environment variable must be set (fail-closed)")
	}
	if strings.TrimSpace(cfg.appID) == "" {
		return nil, errors.New("--app-id (or DEVCOUNCIL_APP_ID) is required")
	}
	keyFile := strings.TrimSpace(cfg.privateKeyFile)
	if keyFile == "" {
		return nil, errors.New("--private-key-file (or DEVCOUNCIL_APP_PRIVATE_KEY_FILE) is required")
	}
	pemBytes, err := os.ReadFile(keyFile)
	if err != nil {
		return nil, fmt.Errorf("read GitHub App private key file: %w", err)
	}
	privKey, err := prgateapp.ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		return nil, err
	}

	ghClient := &prgateapp.HTTPGitHubClient{
		AppID:      cfg.appID,
		PrivateKey: privKey,
		APIBase:    cfg.githubAPIBase,
	}

	var entChecker prgateapp.EntitlementChecker
	var agenticChecker prgateapp.AgenticEntitlementChecker
	if strings.TrimSpace(cfg.relayURL) != "" {
		relaySecret := strings.TrimSpace(os.Getenv("GITPULSE_PR_GATE_APP_SECRET"))
		if relaySecret == "" {
			relaySecret = strings.TrimSpace(os.Getenv("DEVCOUNCIL_RELAY_TOKEN"))
		}
		rc := &prgateapp.RelayEntitlementClient{
			BaseURL:      strings.TrimSpace(cfg.relayURL),
			ServiceToken: relaySecret,
		}
		entChecker = rc
		agenticChecker = rc
	}

	scrubber, err := loadScrubber(cfg.dcredactBin)
	if err != nil {
		return nil, err
	}
	signers, err := loadTrustedSigners(cfg.reviewSignersFile)
	if err != nil {
		return nil, err
	}

	var store prgateapp.JobStore
	if strings.TrimSpace(cfg.storeFile) != "" {
		store, err = prgateapp.NewFileJobStore(prgateapp.FileJobStoreConfig{
			Path:           strings.TrimSpace(cfg.storeFile),
			MaxPendingJobs: cfg.queueCapacity,
		})
		if err != nil {
			return nil, err
		}
	}

	runner := &prgateapp.CLIRunner{
		DevCouncilBin: cfg.devcouncilBin,
		DevMapBin:     cfg.devmapBin,
		DCVerifyBin:   cfg.dcverifyBin,
		DCRedactBin:   cfg.dcredactBin,
		BuildIndex:    cfg.buildIndex,
		Timeout:       cfg.gateTimeout,
	}

	var reviewer prgateapp.AgenticReviewer
	if bin := strings.TrimSpace(cfg.manviBin); bin != "" {
		reviewer = &prgateapp.ManviServeClient{
			ManviBin: bin,
			Timeout:  cfg.gateTimeout,
		}
	}

	return prgateapp.NewServer(prgateapp.ServerConfig{
		WebhookSecret:       webhookSecret,
		GitHub:              ghClient,
		Entitlements:        entChecker,
		AgenticEntitlements: agenticChecker,
		Runner:              runner,
		Reviewer:            reviewer,
		Scrubber:            scrubber,
		TrustedSigners:      signers,
		Store:               store,
		WorkerCount:         cfg.workers,
		BatchWorkerCount:    cfg.batchWorkers,
		QueueCapacity:       cfg.queueCapacity,
		JobTimeout:          cfg.gateTimeout,
		RateLimitPerMinute:  cfg.rateLimitPerMinute,
	}), nil
}

func buildIngressFromEnv(cfg appConfig) (*prgateapp.IngressService, error) {
	if strings.TrimSpace(cfg.privateKeyFile) != "" {
		return nil, errors.New("least-privilege violation: ingress role must NOT be configured with a GitHub App private key")
	}
	webhookSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_WEBHOOK_SECRET"))
	if webhookSecret == "" {
		return nil, errors.New("DEVCOUNCIL_WEBHOOK_SECRET environment variable must be set (fail-closed)")
	}
	if strings.TrimSpace(cfg.storeFile) == "" {
		return nil, errors.New("--store-file is required for ingress role")
	}
	store, err := prgateapp.NewFileJobStore(prgateapp.FileJobStoreConfig{
		Path:           strings.TrimSpace(cfg.storeFile),
		MaxPendingJobs: cfg.queueCapacity,
	})
	if err != nil {
		return nil, err
	}
	return prgateapp.NewIngressService(prgateapp.IngressConfig{
		WebhookSecret:      webhookSecret,
		Store:              store,
		RateLimitPerMinute: cfg.rateLimitPerMinute,
	}), nil
}

func buildWorkerFromEnv(cfg appConfig) (*prgateapp.ReviewWorkerPool, error) {
	if strings.TrimSpace(cfg.privateKeyFile) != "" {
		return nil, errors.New("least-privilege violation: worker role must NOT hold a GitHub App private key")
	}
	if strings.TrimSpace(cfg.storeFile) == "" {
		return nil, errors.New("--store-file is required for worker role")
	}
	if strings.TrimSpace(cfg.publisherURL) == "" {
		return nil, errors.New("--publisher-url is required for worker role")
	}
	pubSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_PUBLISHER_SECRET"))
	if pubSecret == "" {
		return nil, errors.New("DEVCOUNCIL_PUBLISHER_SECRET environment variable must be set for worker role")
	}
	store, err := prgateapp.NewFileJobStore(prgateapp.FileJobStoreConfig{
		Path:           strings.TrimSpace(cfg.storeFile),
		MaxPendingJobs: cfg.queueCapacity,
	})
	if err != nil {
		return nil, err
	}
	pubClient := &prgateapp.HTTPPublisherClient{
		BaseURL:      strings.TrimSpace(cfg.publisherURL),
		ServiceToken: pubSecret,
	}
	var entChecker prgateapp.EntitlementChecker
	var agenticChecker prgateapp.AgenticEntitlementChecker
	if strings.TrimSpace(cfg.relayURL) != "" {
		relaySecret := strings.TrimSpace(os.Getenv("GITPULSE_PR_GATE_APP_SECRET"))
		if relaySecret == "" {
			relaySecret = strings.TrimSpace(os.Getenv("DEVCOUNCIL_RELAY_TOKEN"))
		}
		rc := &prgateapp.RelayEntitlementClient{
			BaseURL:      strings.TrimSpace(cfg.relayURL),
			ServiceToken: relaySecret,
		}
		entChecker = rc
		agenticChecker = rc
	}
	runner := &prgateapp.CLIRunner{
		DevCouncilBin: cfg.devcouncilBin,
		DevMapBin:     cfg.devmapBin,
		DCVerifyBin:   cfg.dcverifyBin,
		DCRedactBin:   cfg.dcredactBin,
		BuildIndex:    cfg.buildIndex,
		Timeout:       cfg.gateTimeout,
	}
	var reviewer prgateapp.AgenticReviewer
	if bin := strings.TrimSpace(cfg.manviBin); bin != "" {
		reviewer = &prgateapp.ManviServeClient{
			ManviBin: bin,
			Timeout:  cfg.gateTimeout,
		}
	}
	return prgateapp.NewReviewWorkerPool(prgateapp.WorkerPoolConfig{
		Store:               store,
		Tokens:              pubClient,
		Publisher:           pubClient,
		StaticEntitlements:  entChecker,
		AgenticEntitlements: agenticChecker,
		Runner:              runner,
		Reviewer:            reviewer,
		FlexWorkers:         cfg.workers,
		BatchWorkers:        cfg.batchWorkers,
		JobTimeout:          cfg.gateTimeout,
	}), nil
}

func buildPublisherFromEnv(cfg appConfig) (*prgateapp.PublisherService, error) {
	if strings.TrimSpace(cfg.appID) == "" {
		return nil, errors.New("--app-id (or DEVCOUNCIL_APP_ID) is required")
	}
	keyFile := strings.TrimSpace(cfg.privateKeyFile)
	if keyFile == "" {
		return nil, errors.New("--private-key-file (or DEVCOUNCIL_APP_PRIVATE_KEY_FILE) is required")
	}
	pubSecret := strings.TrimSpace(os.Getenv("DEVCOUNCIL_PUBLISHER_SECRET"))
	if pubSecret == "" {
		return nil, errors.New("DEVCOUNCIL_PUBLISHER_SECRET environment variable must be set for publisher role")
	}
	pemBytes, err := os.ReadFile(keyFile)
	if err != nil {
		return nil, fmt.Errorf("read GitHub App private key file: %w", err)
	}
	privKey, err := prgateapp.ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		return nil, err
	}
	scrubber, err := loadScrubber(cfg.dcredactBin)
	if err != nil {
		return nil, err
	}
	signers, err := loadTrustedSigners(cfg.reviewSignersFile)
	if err != nil {
		return nil, err
	}
	ghClient := &prgateapp.HTTPGitHubClient{
		AppID:      cfg.appID,
		PrivateKey: privKey,
		APIBase:    cfg.githubAPIBase,
	}
	return prgateapp.NewPublisherService(prgateapp.PublisherConfig{
		GitHub:             ghClient,
		Scrubber:           scrubber,
		TrustedSigners:     signers,
		InternalAuthSecret: pubSecret,
	}), nil
}

func run(args []string) int {
	fs := flag.NewFlagSet("devcouncil-app", flag.ContinueOnError)
	cfg := appConfig{}
	fs.StringVar(&cfg.role, "role", envOr("DEVCOUNCIL_APP_ROLE", "all"), "Service role: all | ingress | worker | publisher")
	fs.StringVar(&cfg.listenAddr, "listen", envOr("DEVCOUNCIL_APP_LISTEN", "127.0.0.1:8080"), "HTTP listen address")
	fs.StringVar(&cfg.storeFile, "store-file", os.Getenv("DEVCOUNCIL_APP_STORE_FILE"), "Path to durable job queue state file")
	fs.StringVar(&cfg.publisherURL, "publisher-url", os.Getenv("DEVCOUNCIL_PUBLISHER_URL"), "Isolated publisher service URL (worker role)")
	fs.StringVar(&cfg.appID, "app-id", os.Getenv("DEVCOUNCIL_APP_ID"), "GitHub App ID (publisher / all)")
	fs.StringVar(&cfg.privateKeyFile, "private-key-file", os.Getenv("DEVCOUNCIL_APP_PRIVATE_KEY_FILE"), "Path to GitHub App RSA private key PEM file (publisher / all only)")
	fs.StringVar(&cfg.reviewSignersFile, "review-signers-file", os.Getenv("DEVCOUNCIL_REVIEW_SIGNERS_FILE"), "Path to trusted Ed25519 review signers JSON file")
	fs.StringVar(&cfg.githubAPIBase, "github-api-base", envOr("DEVCOUNCIL_GITHUB_API_BASE", prgateapp.DefaultGitHubAPIBase), "GitHub REST API base URL")
	fs.StringVar(&cfg.relayURL, "relay-url", os.Getenv("DEVCOUNCIL_RELAY_URL"), "GitPulse Relay base URL for private-repo and agentic budget entitlement enforcement")
	fs.StringVar(&cfg.devcouncilBin, "devcouncil-bin", envOr("DEVCOUNCIL_BIN", "devcouncil"), "Path to pinned devcouncil binary")
	fs.StringVar(&cfg.devmapBin, "devmap-bin", os.Getenv("DEVMAP_BIN"), "Path to pinned devmap binary")
	fs.StringVar(&cfg.dcverifyBin, "dcverify-bin", os.Getenv("DCVERIFY_BIN"), "Path to pinned dcverify binary")
	fs.StringVar(&cfg.dcredactBin, "dcredact-bin", os.Getenv("DCREDACT_BIN"), "Optional path to pinned dcredact binary")
	fs.StringVar(&cfg.manviBin, "manvi-bin", os.Getenv("MANVI_BIN"), "Optional path to pinned manvi binary for work.review.pr")
	fs.BoolVar(&cfg.buildIndex, "build-index", true, "Run devmap build before blast")
	fs.DurationVar(&cfg.gateTimeout, "timeout", 5*time.Minute, "Per-PR background verification timeout")
	fs.IntVar(&cfg.workers, "workers", prgateapp.DefaultWorkerCount, "Bounded concurrent flex-lane worker count")
	fs.IntVar(&cfg.batchWorkers, "batch-workers", 0, "Bounded concurrent batch-lane worker count")
	fs.IntVar(&cfg.queueCapacity, "queue-capacity", prgateapp.DefaultQueueCapacity, "Bounded pending webhook queue capacity")
	fs.IntVar(&cfg.rateLimitPerMinute, "rate-limit-per-minute", prgateapp.DefaultRateLimitPerMinute, "Per-installation/repo webhook rate limit per minute")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 64
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	var (
		handler    http.Handler
		shutdownFn func(context.Context) error
	)
	switch strings.ToLower(strings.TrimSpace(cfg.role)) {
	case "", "all":
		srv, err := buildServerFromEnv(cfg)
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-app: %v\n", err)
			return 2
		}
		handler = srv.Handler()
		shutdownFn = srv.Shutdown
	case "ingress":
		ing, err := buildIngressFromEnv(cfg)
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-app (ingress): %v\n", err)
			return 2
		}
		handler = ing.Handler()
	case "publisher":
		pub, err := buildPublisherFromEnv(cfg)
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-app (publisher): %v\n", err)
			return 2
		}
		handler = pub.Handler()
	case "worker":
		pool, err := buildWorkerFromEnv(cfg)
		if err != nil {
			fmt.Fprintf(os.Stderr, "devcouncil-app (worker): %v\n", err)
			return 2
		}
		<-ctx.Done()
		shutCtx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
		defer cancel()
		_ = pool.Shutdown(shutCtx)
		return 0
	default:
		fmt.Fprintf(os.Stderr, "devcouncil-app: unsupported --role %q (want all|ingress|worker|publisher)\n", cfg.role)
		return 64
	}

	// Webhook / RPC handlers return quickly; short HTTP write timeout protects
	// against slowloris while background workers run up to gateTimeout.
	httpSrv := &http.Server{
		Addr:              cfg.listenAddr,
		Handler:           handler,
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       15 * time.Second,
		WriteTimeout:      15 * time.Second,
		IdleTimeout:       60 * time.Second,
	}

	errCh := make(chan error, 1)
	go func() {
		fmt.Fprintf(os.Stderr, "devcouncil-app (%s): listening on %s\n", cfg.role, cfg.listenAddr)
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
		if shutdownFn != nil {
			_ = shutdownFn(shutCtx)
		}
		return 0
	case err := <-errCh:
		if shutdownFn != nil {
			_ = shutdownFn(context.Background())
		}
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

func main() {
	os.Exit(run(os.Args[1:]))
}
