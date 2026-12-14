package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultAutoFixIntentsPath is the HMAC-authenticated relay endpoint that
	// accepts signed PR Gate auto-fix intents.
	DefaultAutoFixIntentsPath = "/v1/autofix/intents"
	// MaxAutoFixIntentFindings bounds findings embedded in a single intent.
	MaxAutoFixIntentFindings = 50
)

// AutoFixFinding aliases AutoFixFindingSummary for callers referencing the
// unified relay queue finding schema.
type AutoFixFinding = AutoFixFindingSummary

// IntentPublisher publishes scrubbed PR Gate auto-fix intents to the unified
// relay queue. Failures are non-fatal so GitHub Check Runs always complete.
type IntentPublisher interface {
	PublishIntent(ctx context.Context, intent AutoFixIntent) error
}

// RelayIntentPublisher posts HMAC-SHA256 signed AutoFixIntent payloads to the
// unified Go relay (`POST /v1/autofix/intents`) reusing the canonical app
// service signature scheme from `entitlement.go`.
type RelayIntentPublisher struct {
	BaseURL      string
	EndpointPath string // defaults to DefaultAutoFixIntentsPath
	ServiceToken string // shared HMAC secret between devcouncil-app and relay
	HTTPClient   *http.Client
	Now          func() time.Time
}

func (p *RelayIntentPublisher) endpointPath() string {
	path := strings.TrimSpace(p.EndpointPath)
	if path == "" {
		return DefaultAutoFixIntentsPath
	}
	if !strings.HasPrefix(path, "/") {
		path = "/" + path
	}
	return path
}

func (p *RelayIntentPublisher) endpoint() (string, string, error) {
	base := strings.TrimRight(strings.TrimSpace(p.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("relay intent URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", "", errors.New("relay intent URL must use https://")
	}
	if strings.TrimSpace(p.ServiceToken) == "" {
		return "", "", errors.New("relay app service secret is not configured")
	}
	path := p.endpointPath()
	return base + path, path, nil
}

// PublishIntent marshals and HMAC-signs intent and posts it to the relay.
func (p *RelayIntentPublisher) PublishIntent(ctx context.Context, intent AutoFixIntent) error {
	endpoint, path, err := p.endpoint()
	if err != nil {
		return err
	}
	payload, err := json.Marshal(intent)
	if err != nil {
		return fmt.Errorf("marshal autofix intent: %w", err)
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return fmt.Errorf("build autofix intent request: %w", err)
	}

	nowFn := p.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(p.ServiceToken), http.MethodPost, path, ts, payload)

	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	httpReq.Header.Set(HeaderAppTimestamp, ts)
	httpReq.Header.Set(HeaderAppSignature, sig)

	client := p.HTTPClient
	if client == nil {
		client = &http.Client{
			Timeout: 10 * time.Second,
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return fmt.Errorf("publish autofix intent: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 16*1024))

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("relay autofix intent endpoint returned HTTP %d", resp.StatusCode)
	}
	return nil
}

// BuildScrubbedAutoFixIntent constructs an AutoFixIntent from a failing,
// non-degraded PR Gate report and scrubs all finding messages fail-closed
// through scrubber (or the pure-Go fallback scrubber when scrubber is nil).
func BuildScrubbedAutoFixIntent(
	ctx context.Context,
	job prGateJob,
	report prgate.Report,
	scrubber *redact.Scrubber,
	now time.Time,
) (AutoFixIntent, error) {
	findings := make([]AutoFixFindingSummary, 0, min(len(report.Findings), MaxAutoFixIntentFindings))
	for _, f := range report.Findings {
		if len(findings) >= MaxAutoFixIntentFindings {
			break
		}
		path := f.Path
		if path != "" && path != "[withheld-secret-path]" {
			if err := gitrev.CheckRepoPath(path); err != nil {
				path = ""
			}
		}
		rawMsg := sanitizeAnnotationText(f.Message)
		if rawMsg == "" {
			rawMsg = "DevCouncil PR Gate finding (" + sanitizeCode(f.GapType) + ")"
		}
		scrubbedMsg, err := scrubber.Scrub(ctx, rawMsg)
		if err != nil {
			return AutoFixIntent{}, fmt.Errorf("scrub autofix finding message: %w", err)
		}
		line := f.Line
		if line < 0 {
			line = 0
		}
		findings = append(findings, AutoFixFindingSummary{
			Path:       path,
			Line:       line,
			GapType:    sanitizeCode(f.GapType),
			Severity:   sanitizeCode(f.Severity),
			Blocking:   f.Blocking,
			HardSafety: f.HardSafety,
			Message:    strings.TrimSpace(scrubbedMsg),
		})
	}

	intent := AutoFixIntent{
		Schema:            AutoFixIntentSchema,
		Owner:             job.owner,
		Repo:              job.repoName,
		PullNumber:        job.pullNumber,
		BaseSHA:           job.baseSHA,
		HeadSHA:           job.headSHA,
		HeadRef:           strings.TrimSpace(job.headRef),
		IsCrossRepository: job.crossRepository,
		CheckRunName:      CheckRunName,
		Conclusion:        "failure",
		BlockingFindings:  report.Summary.BlockingFindings,
		DegradedCount:     max(len(report.Degraded), report.Summary.Degraded),
		Findings:          findings,
		GeneratedAt:       now.UTC().Format(time.RFC3339),
	}

	// Defense-in-depth: scrub the serialized JSON payload as well so no secret
	// pattern can leak through any field, failing closed on any redaction error.
	rawJSON, err := json.Marshal(intent)
	if err != nil {
		return AutoFixIntent{}, fmt.Errorf("marshal autofix intent for scrub: %w", err)
	}
	scrubbedJSON, err := prgate.ScrubJSON(ctx, rawJSON, scrubber)
	if err != nil {
		return AutoFixIntent{}, fmt.Errorf("scrub autofix intent json: %w", err)
	}
	var verified AutoFixIntent
	if err := json.Unmarshal(scrubbedJSON, &verified); err != nil {
		return AutoFixIntent{}, fmt.Errorf("decode scrubbed autofix intent: %w", err)
	}
	return verified, nil
}
