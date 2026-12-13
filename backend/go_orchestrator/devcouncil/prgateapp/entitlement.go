package prgateapp

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"
)

const (
	// DefaultEntitlementPath is the HMAC-authenticated app entitlement endpoint
	// served by `gitpulse-relay` (locked cross-repo contract #74).
	DefaultEntitlementPath = "/v1/pr-gate/app-authorize"
	// DefaultUsageReceiptPath is the HMAC-authenticated idempotent usage
	// settlement endpoint served by `gitpulse-relay`.
	DefaultUsageReceiptPath = "/v1/pr-gate/app-usage-receipt"
	// HeaderAppTimestamp carries the Unix timestamp (seconds) covered by the HMAC.
	HeaderAppTimestamp = "X-DevCouncil-Timestamp"
	// HeaderAppSignature carries `sha256=<hex>` HMAC-SHA256 over the canonical request.
	HeaderAppSignature = "X-DevCouncil-Signature"

	// Execution modes requested from `gitpulse-relay`.
	ModeStaticOnly     = "static_only"
	ModeAgenticReview  = "agentic_review"
	ModeAgenticAutofix = "agentic_autofix"
)

// EntitlementRequest describes the private/internal repository being checked
// server-side against `gitpulse-relay` (keyed on immutable GitHub IDs).
type EntitlementRequest struct {
	HeadSHA              string `json:"head_sha"`
	InstallationID       int64  `json:"installation_id"`
	RepositoryID         string `json:"repository_id"`
	RepositoryName       string `json:"repository_name"`
	RepositoryOwnerID    int64  `json:"repository_owner_id"`
	RepositoryVisibility string `json:"repository_visibility"`
	RequestedMode        string `json:"requested_mode,omitempty"`
}

// EntitlementResult is the fail-closed entitlement and budget-lease decision
// returned by `gitpulse-relay` or an injected test double. DevCouncil holds
// zero billing logic or pricing tables and strictly enforces these limits.
type EntitlementResult struct {
	Allowed           bool   `json:"allowed"`
	StaticAllowed     bool   `json:"static_allowed,omitempty"`
	AgenticAllowed    bool   `json:"agentic_allowed,omitempty"`
	AutofixAllowed    bool   `json:"autofix_allowed,omitempty"`
	BudgetLeaseID     string `json:"budget_lease_id,omitempty"`
	MaxInputTokens    int    `json:"max_input_tokens,omitempty"`
	MaxCostCents      int    `json:"max_cost_cents,omitempty"`
	InferenceTier     string `json:"inference_tier,omitempty"`
	Tier              string `json:"tier,omitempty"`
	ReposUsed         int    `json:"repos_used,omitempty"`
	MaxRepos          int    `json:"max_repos,omitempty"`
	Unlimited         bool   `json:"unlimited,omitempty"`
	ReasonCode        string `json:"code,omitempty"`
	QuotaLimited      bool   `json:"quota_limited,omitempty"`
	TierRequired      bool   `json:"tier_required,omitempty"`
	ConsentRequired   bool   `json:"consent_required,omitempty"`
	AgenticCapReached bool   `json:"agentic_cap_reached,omitempty"`
	Message           string `json:"message,omitempty"`
}

// UsageReceipt is the idempotent HMAC-signed usage settlement payload sent to
// `gitpulse-relay` after a leased PR Gate run finishes.
type UsageReceipt struct {
	BudgetLeaseID  string `json:"budget_lease_id"`
	IdempotencyKey string `json:"idempotency_key,omitempty"`
	RepositoryID   string `json:"repository_id,omitempty"`
	HeadSHA        string `json:"head_sha,omitempty"`
	Mode           string `json:"mode,omitempty"`
	InputTokens    int    `json:"input_tokens"`
	OutputTokens   int    `json:"output_tokens"`
	InferenceTier  string `json:"inference_tier,omitempty"`
	Status         string `json:"status,omitempty"`
}

// EntitlementChecker verifies whether a private/internal repository is
// entitled to run the hosted DevCouncil PR Gate.
type EntitlementChecker interface {
	CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error)
}

// UsageReceiptReporter submits an idempotent signed usage receipt to
// `gitpulse-relay` to settle a short-lived budget lease.
type UsageReceiptReporter interface {
	ReportUsageReceipt(ctx context.Context, receipt UsageReceipt) error
}

// ComputeAppServiceSignature computes the canonical HMAC-SHA256 signature
// authenticating `devcouncil-app` to `gitpulse-relay`:
//
//	sha256=<hex(HMAC-SHA256(secret, method "\n" path "\n" timestamp "\n" hex(sha256(body))))>
func ComputeAppServiceSignature(secret, method, path, timestamp string, body []byte) string {
	bodySum := sha256.Sum256(body)
	canonical := method + "\n" + path + "\n" + timestamp + "\n" + hex.EncodeToString(bodySum[:])
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write([]byte(canonical))
	return "sha256=" + hex.EncodeToString(mac.Sum(nil))
}

// VerifyAppServiceSignature validates an incoming app service signature in
// constant time (for relay parity tests and verification).
func VerifyAppServiceSignature(secret, method, path, timestamp string, body []byte, sigHeader string) bool {
	if secret == "" || timestamp == "" {
		return false
	}
	expected := ComputeAppServiceSignature(secret, method, path, timestamp, body)
	return hmac.Equal([]byte(expected), []byte(strings.TrimSpace(sigHeader)))
}

// RelayEntitlementClient checks private-repository entitlements against
// `gitpulse-relay` over HTTPS (or loopback HTTP in tests) using an HMAC-SHA256
// app service credential.
type RelayEntitlementClient struct {
	BaseURL      string
	EndpointPath string // defaults to /v1/pr-gate/app-authorize
	ReceiptPath  string // defaults to /v1/pr-gate/app-usage-receipt
	ServiceToken string // shared HMAC secret between devcouncil-app and gitpulse-relay
	HTTPClient   *http.Client
	Now          func() time.Time
}

func (c *RelayEntitlementClient) endpointPath() string {
	p := strings.TrimSpace(c.EndpointPath)
	if p == "" {
		return DefaultEntitlementPath
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return p
}

func (c *RelayEntitlementClient) receiptPath() string {
	p := strings.TrimSpace(c.ReceiptPath)
	if p == "" {
		return DefaultUsageReceiptPath
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return p
}

func (c *RelayEntitlementClient) endpointFor(path string) (string, string, error) {
	base := strings.TrimRight(strings.TrimSpace(c.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("relay entitlement URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", "", errors.New("relay entitlement URL must use https://")
	}
	if strings.TrimSpace(c.ServiceToken) == "" {
		return "", "", errors.New("relay app service secret is not configured")
	}
	return base + path, path, nil
}

func (c *RelayEntitlementClient) endpoint() (string, string, error) {
	return c.endpointFor(c.endpointPath())
}

func isLoopbackHTTP(raw string) bool {
	rest, ok := strings.CutPrefix(raw, "http://")
	if !ok {
		return false
	}
	host := strings.SplitN(rest, "/", 2)[0]
	return host == "127.0.0.1" || strings.HasPrefix(host, "127.0.0.1:") ||
		host == "localhost" || strings.HasPrefix(host, "localhost:") ||
		host == "[::1]" || strings.HasPrefix(host, "[::1]:")
}

// CheckPrivateRepo posts the HMAC-signed entitlement check to `gitpulse-relay`
// and fails closed on any non-200 status, malformed response, or missing
// `allowed: true`.
func (c *RelayEntitlementClient) CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error) {
	endpoint, path, err := c.endpoint()
	if err != nil {
		return EntitlementResult{Allowed: false, ReasonCode: "entitlement_unconfigured"}, err
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return EntitlementResult{Allowed: false, ReasonCode: "marshal_error"}, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return EntitlementResult{Allowed: false, ReasonCode: "request_error"}, err
	}

	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(c.ServiceToken), http.MethodPost, path, ts, payload)

	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	httpReq.Header.Set(HeaderAppTimestamp, ts)
	httpReq.Header.Set(HeaderAppSignature, sig)

	client := c.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 15 * time.Second}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: "relay_unreachable",
			Message:    "entitlement service unreachable",
		}, fmt.Errorf("relay entitlement request: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return EntitlementResult{Allowed: false, ReasonCode: "relay_read_error"}, err
	}

	var parsed struct {
		Allowed           bool   `json:"allowed"`
		StaticAllowed     *bool  `json:"static_allowed"`
		AgenticAllowed    bool   `json:"agentic_allowed"`
		AutofixAllowed    bool   `json:"autofix_allowed"`
		BudgetLeaseID     string `json:"budget_lease_id"`
		MaxInputTokens    int    `json:"max_input_tokens"`
		MaxCostCents      int    `json:"max_cost_cents"`
		InferenceTier     string `json:"inference_tier"`
		Tier              string `json:"tier"`
		Plan              string `json:"plan"`
		ReposUsed         int    `json:"repos_used"`
		MaxRepos          int    `json:"max_repos"`
		Unlimited         bool   `json:"unlimited"`
		Reason            string `json:"reason"`
		Error             string `json:"error"`
		Code              string `json:"code"`
		Message           string `json:"message"`
		QuotaLimited      bool   `json:"quota_limited"`
		TierRequired      bool   `json:"tier_required"`
		ConsentRequired   bool   `json:"consent_required"`
		AgenticCapReached bool   `json:"agentic_cap_reached"`
	}
	_ = json.Unmarshal(body, &parsed)

	tier := sanitizeCode(parsed.Tier)
	if tier == "" {
		tier = sanitizeCode(parsed.Plan)
	}
	code := sanitizeCode(parsed.Error)
	if code == "" {
		code = sanitizeCode(parsed.Code)
	}
	if code == "" {
		code = sanitizeCode(parsed.Reason)
	}
	leaseID := sanitizeCode(parsed.BudgetLeaseID)
	inferenceTier := sanitizeInferenceTier(parsed.InferenceTier)
	maxInputTokens := parsed.MaxInputTokens
	if maxInputTokens < 0 {
		maxInputTokens = 0
	}
	maxCostCents := parsed.MaxCostCents
	if maxCostCents < 0 {
		maxCostCents = 0
	}
	consentRequired := parsed.ConsentRequired || code == "metered_compute_consent_required"
	agenticCapReached := parsed.AgenticCapReached || code == "pr_gate_agentic_cap_reached" || code == "grant_cap_reached"

	if resp.StatusCode == http.StatusPaymentRequired || resp.StatusCode == http.StatusForbidden {
		if code == "" {
			code = "feature_required"
		}
		return EntitlementResult{
			Allowed:           false,
			StaticAllowed:     false,
			AgenticAllowed:    false,
			AutofixAllowed:    false,
			Tier:              tier,
			ReasonCode:        code,
			TierRequired:      !consentRequired && !agenticCapReached,
			QuotaLimited:      parsed.QuotaLimited || strings.Contains(code, "quota"),
			ConsentRequired:   consentRequired,
			AgenticCapReached: agenticCapReached,
		}, nil
	}
	if resp.StatusCode == http.StatusTooManyRequests {
		if code == "" {
			code = "pr_gate_quota_exceeded"
		}
		return EntitlementResult{
			Allowed:           false,
			StaticAllowed:     false,
			AgenticAllowed:    false,
			AutofixAllowed:    false,
			Tier:              tier,
			ReasonCode:        code,
			QuotaLimited:      true,
			AgenticCapReached: agenticCapReached,
		}, nil
	}
	if resp.StatusCode != http.StatusOK {
		if code == "" {
			code = fmt.Sprintf("relay_http_%d", resp.StatusCode)
		}
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: code,
		}, fmt.Errorf("relay entitlement returned HTTP %d", resp.StatusCode)
	}

	staticAllowed := parsed.Allowed
	if parsed.StaticAllowed != nil {
		staticAllowed = *parsed.StaticAllowed
	}
	// Fail-closed lease invariant: agentic review and auto-fix NEVER run without
	// a non-empty relay-issued budget_lease_id.
	agenticAllowed := parsed.AgenticAllowed && leaseID != ""
	autofixAllowed := parsed.AutofixAllowed && leaseID != ""

	effectiveAllowed := parsed.Allowed || staticAllowed || agenticAllowed || autofixAllowed
	if !effectiveAllowed {
		if code == "" {
			code = "entitlement_denied"
		}
		return EntitlementResult{
			Allowed:           false,
			StaticAllowed:     false,
			AgenticAllowed:    false,
			AutofixAllowed:    false,
			Tier:              tier,
			ReasonCode:        code,
			QuotaLimited:      parsed.QuotaLimited || strings.Contains(code, "quota"),
			TierRequired:      parsed.TierRequired || (!consentRequired && !agenticCapReached && (strings.Contains(code, "tier") || strings.Contains(code, "feature"))),
			ConsentRequired:   consentRequired,
			AgenticCapReached: agenticCapReached,
		}, nil
	}
	return EntitlementResult{
		Allowed:           true,
		StaticAllowed:     staticAllowed,
		AgenticAllowed:    agenticAllowed,
		AutofixAllowed:    autofixAllowed,
		BudgetLeaseID:     leaseID,
		MaxInputTokens:    maxInputTokens,
		MaxCostCents:      maxCostCents,
		InferenceTier:     inferenceTier,
		Tier:              tier,
		ReposUsed:         parsed.ReposUsed,
		MaxRepos:          parsed.MaxRepos,
		Unlimited:         parsed.Unlimited,
		ReasonCode:        code,
		ConsentRequired:   consentRequired,
		AgenticCapReached: agenticCapReached,
	}, nil
}

// ReportUsageReceipt submits an idempotent HMAC-signed usage settlement receipt
// to `gitpulse-relay` for a completed leased run.
func (c *RelayEntitlementClient) ReportUsageReceipt(ctx context.Context, receipt UsageReceipt) error {
	leaseID := sanitizeCode(receipt.BudgetLeaseID)
	if leaseID == "" {
		return errors.New("budget_lease_id is required for usage receipt")
	}
	receipt.BudgetLeaseID = leaseID
	if strings.TrimSpace(receipt.IdempotencyKey) == "" {
		receipt.IdempotencyKey = leaseID
	}
	if receipt.InputTokens < 0 {
		receipt.InputTokens = 0
	}
	if receipt.OutputTokens < 0 {
		receipt.OutputTokens = 0
	}
	receipt.InferenceTier = sanitizeInferenceTier(receipt.InferenceTier)

	endpoint, path, err := c.endpointFor(c.receiptPath())
	if err != nil {
		return err
	}
	payload, err := json.Marshal(receipt)
	if err != nil {
		return fmt.Errorf("marshal usage receipt: %w", err)
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return fmt.Errorf("build usage receipt request: %w", err)
	}

	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(c.ServiceToken), http.MethodPost, path, ts, payload)

	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	httpReq.Header.Set("Idempotency-Key", receipt.IdempotencyKey)
	httpReq.Header.Set(HeaderAppTimestamp, ts)
	httpReq.Header.Set(HeaderAppSignature, sig)

	client := c.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 15 * time.Second}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return fmt.Errorf("relay usage receipt request: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 64*1024))

	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("relay usage receipt returned HTTP %d", resp.StatusCode)
	}
	return nil
}

func sanitizeInferenceTier(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "flex":
		return "flex"
	case "batch":
		return "batch"
	default:
		return ""
	}
}

func sanitizeCode(raw string) string {
	var b strings.Builder
	for i := 0; i < len(raw) && b.Len() < 64; i++ {
		c := raw[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '_' || c == '-' || c == '.' {
			b.WriteByte(c)
		}
	}
	return b.String()
}
