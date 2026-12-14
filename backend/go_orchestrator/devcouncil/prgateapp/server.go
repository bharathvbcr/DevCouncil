package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultWorkerCount bounds concurrent PR clone + analysis jobs.
	DefaultWorkerCount = 4
	// DefaultQueueCapacity bounds pending accepted webhooks before returning 503.
	DefaultQueueCapacity = 64
	// DefaultJobTimeout bounds each background PR Gate execution.
	DefaultJobTimeout = 5 * time.Minute
	// DefaultRateLimitPerMinute bounds accepted webhooks per installation/repo.
	DefaultRateLimitPerMinute = 30
)

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret       string
	GitHub              GitHubClient
	Entitlements        EntitlementChecker
	AgenticEntitlements AgenticEntitlementChecker
	Runner              Runner
	Reviewer            AgenticReviewer
	BatchSubmitter      BatchReviewSubmitter
	Notifier            RelayNotifier
	Scrubber            *redact.Scrubber
	TrustedSigners      dc.ReviewSigners
	Store               JobStore
	Deliveries          *DeliveryCache
	RateLimiter         *KeyedRateLimiter
	WorkerCount         int
	BatchWorkerCount    int
	QueueCapacity       int
	JobTimeout          time.Duration
	RateLimitPerMinute  int
}

type prGateJob struct {
	deliveryID   string
	eventType    string // "pull_request" | "merge_group"
	baseRef      string
	baseSHA      string
	headSHA      string
	pullNumber   int
	repository   RepositoryBody
	installation InstallationRef
	owner        string
	repoName     string
	// headRef and crossRepository describe the pull request head branch for
	// auto-fix intents; both are zero for merge_group jobs.
	headRef         string
	crossRepository bool
}

// Server composes IngressService, a durable JobStore, ReviewWorkerPool, and
// PublisherService into a single convenient facade while preserving strict
// internal service boundaries.
type Server struct {
	cfg       ServerConfig
	store     JobStore
	ingress   *IngressService
	publisher *PublisherService
	workers   *ReviewWorkerPool
}

// NewServer constructs a Server composing IngressService, JobStore,
// PublisherService, and ReviewWorkerPool.
// Call Shutdown(ctx) when stopping the server to drain in-flight jobs cleanly.
func NewServer(cfg ServerConfig) *Server {
	queueCap := cfg.QueueCapacity
	if queueCap <= 0 {
		queueCap = DefaultQueueCapacity
	}
	store := cfg.Store
	if store == nil {
		store = NewMemoryJobStore(queueCap)
	}
	publisher := NewPublisherService(PublisherConfig{
		GitHub:         cfg.GitHub,
		Scrubber:       cfg.Scrubber,
		TrustedSigners: cfg.TrustedSigners,
		Notifier:       cfg.Notifier,
	})
	ingress := NewIngressService(IngressConfig{
		WebhookSecret:      cfg.WebhookSecret,
		Store:              store,
		RateLimiter:        cfg.RateLimiter,
		RateLimitPerMinute: cfg.RateLimitPerMinute,
		RequireGitHubReady: func() bool {
			return cfg.GitHub != nil
		},
	})
	workers := NewReviewWorkerPool(WorkerPoolConfig{
		Store:               store,
		Tokens:              publisher,
		Publisher:           publisher,
		StaticEntitlements:  cfg.Entitlements,
		AgenticEntitlements: cfg.AgenticEntitlements,
		Runner:              cfg.Runner,
		Reviewer:            cfg.Reviewer,
		BatchSubmitter:      cfg.BatchSubmitter,
		FlexWorkers:         cfg.WorkerCount,
		BatchWorkers:        cfg.BatchWorkerCount,
		JobTimeout:          cfg.JobTimeout,
	})
	return &Server{
		cfg:       cfg,
		store:     store,
		ingress:   ingress,
		publisher: publisher,
		workers:   workers,
	}
}

// Store returns the underlying durable JobStore.
func (s *Server) Store() JobStore { return s.store }

// Ingress returns the decoupled webhook IngressService.
func (s *Server) Ingress() *IngressService { return s.ingress }

// Publisher returns the isolated PublisherService.
func (s *Server) Publisher() *PublisherService { return s.publisher }

// Workers returns the decoupled ReviewWorkerPool.
func (s *Server) Workers() *ReviewWorkerPool { return s.workers }

// WaitIdle blocks until all currently queued and running jobs finish,
// or until ctx expires. Useful for deterministic tests and graceful draining.
func (s *Server) WaitIdle(ctx context.Context) error {
	return s.workers.WaitIdle(ctx)
}

// Shutdown stops accepting new webhook jobs and waits for active workers to
// drain cleanly until ctx expires.
func (s *Server) Shutdown(ctx context.Context) error {
	return s.workers.Shutdown(ctx)
}

// Handler returns the HTTP handler exposing `GET /healthz` and
// `POST /webhooks/github`.
func (s *Server) Handler() http.Handler {
	return s.ingress.Handler()
}

func buildReportCheckRunWithScrubber(ctx context.Context, headSHA string, report prgate.Report, scrubber *redact.Scrubber) CheckRunRequest {
	isDegraded := len(report.Degraded) > 0 ||
		report.Summary.Degraded > 0 ||
		len(report.Blast.Degraded) > 0 ||
		report.Blast.Error ||
		report.Outcome == prgate.OutcomeError

	// CRITICAL INVARIANT: Degraded NEVER maps to `neutral` or `success`.
	conclusion := "failure"
	if report.Outcome == prgate.OutcomeSuccess && !isDegraded && report.Summary.BlockingFindings == 0 {
		conclusion = "success"
	}

	title := buildCheckTitle(report, conclusion, isDegraded)

	rendered, err := prgate.RenderScrubbed(ctx, report, scrubber)
	var summary string
	if err != nil {
		// Fail closed if egress scrubbing itself fails: never leak unscrubbed output
		// and never report success when egress scrubbing failed.
		conclusion = "failure"
		title = "DevCouncil PR Gate: egress scrubbing failed (failing closed)"
		summary = "Egress redaction failed while rendering the PR Gate summary; failing closed."
	} else {
		summary = rendered.Markdown
		if len(summary) > MaxCheckRunSummaryBytes {
			summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
		}
	}

	annotations := buildCheckAnnotations(report)

	return CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:       title,
			Summary:     summary,
			Annotations: annotations,
		},
	}
}

func buildDegradedCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}

func buildCheckTitle(report prgate.Report, conclusion string, isDegraded bool) string {
	if isDegraded {
		return fmt.Sprintf("DevCouncil PR Gate: degraded (%d incomplete check(s); failing closed)", max(len(report.Degraded), report.Summary.Degraded))
	}
	if conclusion == "success" {
		return fmt.Sprintf("DevCouncil PR Gate: passed (%d file(s) verified)", report.Summary.ChangedFiles)
	}
	return fmt.Sprintf("DevCouncil PR Gate: blocked (%d blocking finding(s))", report.Summary.BlockingFindings)
}

func buildCheckAnnotations(report prgate.Report) []CheckRunAnnotation {
	var out []CheckRunAnnotation
	for _, f := range report.Findings {
		if len(out) >= MaxCheckRunAnnotations {
			break
		}
		if f.Path == "" || f.Path == "[withheld-secret-path]" {
			continue
		}
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			continue
		}
		line := f.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		if f.Blocking || f.HardSafety {
			level = "failure"
		}
		msg := sanitizeAnnotationText(f.Message)
		if msg == "" {
			msg = "DevCouncil PR Gate finding (" + sanitizeCode(f.GapType) + ")"
		}
		out = append(out, CheckRunAnnotation{
			Path:            f.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           "devcouncil/" + sanitizeCode(f.GapType),
			Message:         msg,
		})
	}
	for _, d := range report.Degraded {
		if len(out) >= MaxCheckRunAnnotations {
			break
		}
		if d.Path == "" {
			continue
		}
		if err := gitrev.CheckRepoPath(d.Path); err != nil {
			continue
		}
		out = append(out, CheckRunAnnotation{
			Path:            d.Path,
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "failure",
			Title:           "devcouncil/degraded/" + sanitizeCode(d.Code),
			Message:         sanitizeAnnotationText(d.Message),
		})
	}
	return out
}

func sanitizeAnnotationText(raw string) string {
	var b strings.Builder
	for _, r := range raw {
		if b.Len() >= 240 {
			break
		}
		if r < 0x20 || r == 0x7f {
			b.WriteByte(' ')
		} else {
			b.WriteRune(r)
		}
	}
	return strings.TrimSpace(b.String())
}

func splitOwnerRepo(fullName string) (string, string, bool) {
	owner, repo, ok := strings.Cut(strings.TrimSpace(fullName), "/")
	if !ok || owner == "" || repo == "" || strings.Contains(repo, "/") {
		return "", "", false
	}
	return owner, repo, true
}

func writeJSON(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(payload)
}
