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
	// AutoFixIntentSchema is the versioned machine-readable schema identifier
	// embedded into failing Check Run summaries and optional relay notifications
	// so Waylode Labs can trigger local-first metered auto-fix lanes without
	// expanding hosted GitHub App write permissions.
	AutoFixIntentSchema = "devcouncil.pr_gate.autofix_intent/v1"

	// DefaultAutoFixNotifyPath is the HMAC-authenticated relay endpoint for
	// optional auto-fix intent notifications.
	DefaultAutoFixNotifyPath = "/v1/pr-gate/autofix-intent"

	autoFixBlockOpen  = "<!-- " + AutoFixIntentSchema + "\n"
	autoFixBlockClose = "\n-->"
	maxIntentFindings = 20
)

// AutoFixFindingSummary is a bounded, redacted finding entry attached to an
// AutoFixIntent so local Waylode Labs playbooks can scope remediation.
type AutoFixFindingSummary struct {
	Path       string `json:"path,omitempty"`
	Line       int    `json:"line,omitempty"`
	GapType    string `json:"gap_type,omitempty"`
	Severity   string `json:"severity,omitempty"`
	Blocking   bool   `json:"blocking"`
	HardSafety bool   `json:"hard_safety,omitempty"`
	Message    string `json:"message,omitempty"`
}

// AutoFixIntent is the structured `devcouncil.pr_gate.autofix_intent/v1`
// payload emitted on failing hosted PR Gate Check Runs.
type AutoFixIntent struct {
	Schema            string                  `json:"schema"`
	Owner             string                  `json:"owner"`
	Repo              string                  `json:"repo"`
	PullNumber        int                     `json:"pull_number"`
	BaseSHA           string                  `json:"base_sha"`
	HeadSHA           string                  `json:"head_sha"`
	HeadRef           string                  `json:"head_ref,omitempty"`
	IsCrossRepository bool                    `json:"is_cross_repository"`
	CheckRunName      string                  `json:"check_run_name"`
	Conclusion        string                  `json:"conclusion"`
	BlockingFindings  int                     `json:"blocking_findings"`
	DegradedCount     int                     `json:"degraded_count"`
	Findings          []AutoFixFindingSummary `json:"findings,omitempty"`
	GeneratedAt       string                  `json:"generated_at"`
}

// RelayNotifier optionally publishes failing PR Gate auto-fix intents to
// `gitpulse-relay` so connected Waylode Labs desktop instances can react
// immediately without polling delay.
type RelayNotifier interface {
	NotifyAutoFixIntent(ctx context.Context, intent AutoFixIntent) error
}

// BuildAutoFixIntent constructs a bounded, sanitized AutoFixIntent for a
// failing PR Gate Check Run.
func BuildAutoFixIntent(
	job prGateJob,
	checkReq CheckRunRequest,
	report *prgate.Report,
	now time.Time,
) AutoFixIntent {
	intent := AutoFixIntent{
		Schema:            AutoFixIntentSchema,
		Owner:             job.owner,
		Repo:              job.repoName,
		PullNumber:        job.pullNumber,
		BaseSHA:           job.baseSHA,
		HeadSHA:           job.headSHA,
		HeadRef:           job.headRef,
		IsCrossRepository: job.crossRepository,
		CheckRunName:      CheckRunName,
		Conclusion:        checkReq.Conclusion,
		GeneratedAt:       now.UTC().Format(time.RFC3339),
	}
	if report != nil {
		intent.BlockingFindings = report.Summary.BlockingFindings
		intent.DegradedCount = max(len(report.Degraded), report.Summary.Degraded)
		for _, f := range report.Findings {
			if len(intent.Findings) >= maxIntentFindings {
				break
			}
			if !f.Blocking && !f.HardSafety {
				continue
			}
			path := f.Path
			if path == "[withheld-secret-path]" {
				path = ""
			}
			intent.Findings = append(intent.Findings, AutoFixFindingSummary{
				Path:       path,
				Line:       f.Line,
				GapType:    sanitizeCode(f.GapType),
				Severity:   sanitizeCode(f.Severity),
				Blocking:   f.Blocking,
				HardSafety: f.HardSafety,
				Message:    sanitizeAnnotationText(f.Message),
			})
		}
	}
	return intent
}

// FormatAutoFixIntentBlock encodes intent into a machine-readable HTML comment
// block safe for embedding in a GitHub Check Run Markdown summary.
func FormatAutoFixIntentBlock(intent AutoFixIntent) (string, error) {
	if intent.Schema == "" {
		intent.Schema = AutoFixIntentSchema
	}
	raw, err := json.Marshal(intent)
	if err != nil {
		return "", fmt.Errorf("marshal autofix intent: %w", err)
	}
	// Guard against accidental HTML comment termination in untrusted strings.
	safeJSON := strings.ReplaceAll(string(raw), "-->", "--\\u003e")
	return autoFixBlockOpen + safeJSON + autoFixBlockClose, nil
}

// AppendAutoFixIntentSummary appends the structured intent block to a Check Run
// summary while staying within MaxCheckRunSummaryBytes.
func AppendAutoFixIntentSummary(summary string, intent AutoFixIntent) string {
	block, err := FormatAutoFixIntentBlock(intent)
	if err != nil {
		return summary
	}
	sep := "\n\n"
	if summary == "" {
		sep = ""
	}
	maxSummary := MaxCheckRunSummaryBytes - len(block) - len(sep)
	if maxSummary <= 0 {
		return block
	}
	if len(summary) > maxSummary {
		truncMarker := "\n\n_(truncated)_"
		if maxSummary > len(truncMarker) {
			summary = summary[:maxSummary-len(truncMarker)] + truncMarker
		} else {
			summary = summary[:maxSummary]
		}
	}
	return summary + sep + block
}

// ParseAutoFixIntentBlock extracts and decodes the structured
// `devcouncil.pr_gate.autofix_intent/v1` JSON block from a Check Run summary.
func ParseAutoFixIntentBlock(summary string) (AutoFixIntent, bool, error) {
	start := strings.Index(summary, autoFixBlockOpen)
	if start < 0 {
		return AutoFixIntent{}, false, nil
	}
	rest := summary[start+len(autoFixBlockOpen):]
	end := strings.Index(rest, autoFixBlockClose)
	if end < 0 {
		return AutoFixIntent{}, false, errors.New("unterminated autofix intent block")
	}
	var intent AutoFixIntent
	if err := json.Unmarshal([]byte(strings.TrimSpace(rest[:end])), &intent); err != nil {
		return AutoFixIntent{}, false, fmt.Errorf("decode autofix intent block: %w", err)
	}
	if intent.Schema != AutoFixIntentSchema {
		return AutoFixIntent{}, false, fmt.Errorf("unexpected autofix intent schema %q", intent.Schema)
	}
	return intent, true, nil
}

// ScrubbingRelayNotifier wraps a RelayNotifier and enforces fail-closed
// egress redaction on every AutoFixIntent before delegating to Inner.
type ScrubbingRelayNotifier struct {
	Inner    RelayNotifier
	Scrubber *redact.Scrubber
}

// NotifyAutoFixIntent scrubs intent fail-closed before delegating to Inner.
// If scrubbing fails, Inner is never called.
func (n *ScrubbingRelayNotifier) NotifyAutoFixIntent(ctx context.Context, intent AutoFixIntent) error {
	if n == nil || n.Inner == nil {
		return errors.New("relay notifier is nil")
	}
	scrubbed, err := scrubAutoFixIntent(ctx, n.Scrubber, intent)
	if err != nil {
		return err
	}
	return n.Inner.NotifyAutoFixIntent(ctx, scrubbed)
}

func scrubAutoFixIntentField(ctx context.Context, scrubber *redact.Scrubber, field, value string) (string, error) {
	if value == "" {
		return "", nil
	}
	scrubbed, err := scrubber.Scrub(ctx, value)
	if err != nil {
		return "", fmt.Errorf("scrub autofix intent %s: %w", field, err)
	}
	return scrubbed, nil
}

// scrubAutoFixIntent scrubs all untrusted text and path fields of intent
// fail-closed before JSON marshaling and HMAC signing. Finding paths mutated
// by scrubbing or containing redaction markers are withheld (cleared to "").
func scrubAutoFixIntent(ctx context.Context, scrubber *redact.Scrubber, intent AutoFixIntent) (AutoFixIntent, error) {
	var err error
	if intent.Owner, err = scrubAutoFixIntentField(ctx, scrubber, "owner", intent.Owner); err != nil {
		return AutoFixIntent{}, err
	}
	if intent.Repo, err = scrubAutoFixIntentField(ctx, scrubber, "repo", intent.Repo); err != nil {
		return AutoFixIntent{}, err
	}
	if intent.HeadRef, err = scrubAutoFixIntentField(ctx, scrubber, "head_ref", intent.HeadRef); err != nil {
		return AutoFixIntent{}, err
	}
	if intent.CheckRunName, err = scrubAutoFixIntentField(ctx, scrubber, "check_run_name", intent.CheckRunName); err != nil {
		return AutoFixIntent{}, err
	}
	if intent.Conclusion, err = scrubAutoFixIntentField(ctx, scrubber, "conclusion", intent.Conclusion); err != nil {
		return AutoFixIntent{}, err
	}
	if len(intent.Findings) > 0 {
		scrubbedFindings := make([]AutoFixFindingSummary, len(intent.Findings))
		for i, f := range intent.Findings {
			if f.Path != "" {
				sp, err := scrubAutoFixIntentField(ctx, scrubber, "finding path", f.Path)
				if err != nil {
					return AutoFixIntent{}, err
				}
				if sp != f.Path || containsRedactionMarker(sp) || gitrev.CheckRepoPath(sp) != nil {
					f.Path = ""
				} else {
					f.Path = sp
				}
			}
			if f.GapType, err = scrubAutoFixIntentField(ctx, scrubber, "finding gap_type", f.GapType); err != nil {
				return AutoFixIntent{}, err
			}
			if f.Severity, err = scrubAutoFixIntentField(ctx, scrubber, "finding severity", f.Severity); err != nil {
				return AutoFixIntent{}, err
			}
			if f.Message, err = scrubAutoFixIntentField(ctx, scrubber, "finding message", f.Message); err != nil {
				return AutoFixIntent{}, err
			}
			scrubbedFindings[i] = f
		}
		intent.Findings = scrubbedFindings
	}
	return intent, nil
}

// HTTPRelayNotifier posts HMAC-SHA256 authenticated AutoFixIntent events to
// `gitpulse-relay` over HTTPS (or loopback HTTP in tests).
type HTTPRelayNotifier struct {
	BaseURL      string
	EndpointPath string
	ServiceToken string
	HTTPClient   *http.Client
	Scrubber     *redact.Scrubber
	Now          func() time.Time
}

func (n *HTTPRelayNotifier) endpoint() (string, string, error) {
	base := strings.TrimRight(strings.TrimSpace(n.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("relay notifier URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", "", errors.New("relay notifier URL must use https://")
	}
	if strings.TrimSpace(n.ServiceToken) == "" {
		return "", "", errors.New("relay notifier service token is not configured")
	}
	p := strings.TrimSpace(n.EndpointPath)
	if p == "" {
		p = DefaultAutoFixNotifyPath
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return base + p, p, nil
}

// NotifyAutoFixIntent scrubs intent fail-closed, then sends an HMAC-signed
// POST containing the redacted AutoFixIntent to `gitpulse-relay`.
func (n *HTTPRelayNotifier) NotifyAutoFixIntent(ctx context.Context, intent AutoFixIntent) error {
	endpoint, path, err := n.endpoint()
	if err != nil {
		return err
	}
	scrubbed, err := scrubAutoFixIntent(ctx, n.Scrubber, intent)
	if err != nil {
		return err
	}
	payload, err := json.Marshal(scrubbed)
	if err != nil {
		return fmt.Errorf("marshal autofix intent notification: %w", err)
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	nowFn := n.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(n.ServiceToken), http.MethodPost, path, ts, payload)
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	req.Header.Set(HeaderAppTimestamp, ts)
	req.Header.Set(HeaderAppSignature, sig)

	client := n.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 10 * time.Second}
	}
	resp, err := client.Do(req)
	if err != nil {
		return fmt.Errorf("relay autofix notification request: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 64*1024))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("relay autofix notification failed (HTTP %d)", resp.StatusCode)
	}
	return nil
}
