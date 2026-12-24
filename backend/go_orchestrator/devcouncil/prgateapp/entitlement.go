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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// DefaultEntitlementPath is the HMAC-authenticated app entitlement endpoint
	// served by `gitpulse-relay` (locked cross-repo contract #74).
	DefaultEntitlementPath = "/v1/pr-gate/app-authorize"
	// HeaderAppTimestamp carries the Unix timestamp (seconds) covered by the HMAC.
	HeaderAppTimestamp = "X-DevCouncil-Timestamp"
	// HeaderAppSignature carries `sha256=<hex>` HMAC-SHA256 over the canonical request.
	HeaderAppSignature = "X-DevCouncil-Signature"

	// EgressProviderAWSBedrock is the exact endpoint class for AWS Bedrock.
	EgressProviderAWSBedrock = "aws_bedrock"
	// EgressProviderAnthropicAPI is the exact endpoint class for Anthropic API.
	EgressProviderAnthropicAPI = "anthropic_api"
)

// BudgetEnvelope bounds LLM spend for one metered work.review.pr execution.
type BudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	EnvelopeToken   string `json:"envelope_token"`
	RunID           string `json:"run_id,omitempty"`
}

// EgressConsent records explicit caller/org consent to send redacted diffs and
// review context to a non-local third-party LLM provider endpoint class.
type EgressConsent struct {
	Approved bool   `json:"approved"`
	Provider string `json:"provider"`
}

// IsValidEgressProvider reports whether provider is an exact allowed
// third-party endpoint class ("aws_bedrock" or "anthropic_api").
func IsValidEgressProvider(provider string) bool {
	switch strings.TrimSpace(provider) {
	case EgressProviderAWSBedrock, EgressProviderAnthropicAPI:
		return true
	default:
		return false
	}
}

// ReviewEntitlement is the fail-closed agentic PR review authorization returned
// by `gitpulse-relay`.
type ReviewEntitlement struct {
	Allowed        bool           `json:"allowed"`
	BudgetEnvelope BudgetEnvelope `json:"budget_envelope"`
	EgressConsent  EgressConsent  `json:"egress_consent"`
	ReasonCode     string         `json:"code,omitempty"`
	Message        string         `json:"message,omitempty"`
}

// IsAuthorized reports whether this ReviewEntitlement satisfies every
// fail-closed invariant required before dispatching work.review.pr:
//   - explicit Allowed == true
//   - strictly positive MaxSpendNanoUSD and non-empty EnvelopeToken
//   - explicit EgressConsent.Approved == true and exact endpoint class
func (r *ReviewEntitlement) IsAuthorized() bool {
	if r == nil || !r.Allowed {
		return false
	}
	if r.BudgetEnvelope.MaxSpendNanoUSD <= 0 || strings.TrimSpace(r.BudgetEnvelope.EnvelopeToken) == "" {
		return false
	}
	if !r.EgressConsent.Approved || !IsValidEgressProvider(r.EgressConsent.Provider) {
		return false
	}
	return true
}

// EntitlementRequest describes the repository being checked server-side
// against `gitpulse-relay` (keyed on immutable GitHub IDs).
type EntitlementRequest struct {
	HeadSHA              string `json:"head_sha"`
	InstallationID       int64  `json:"installation_id"`
	RepositoryID         string `json:"repository_id"`
	RepositoryName       string `json:"repository_name"`
	RepositoryOwnerID    int64  `json:"repository_owner_id"`
	RepositoryVisibility string `json:"repository_visibility"`
	RequestReview        bool   `json:"request_review,omitempty"`
}

// EntitlementResult is the fail-closed entitlement decision returned by the
// relay or an injected test double.
type EntitlementResult struct {
	Allowed      bool               `json:"allowed"`
	Tier         string             `json:"tier,omitempty"`
	ReposUsed    int                `json:"repos_used,omitempty"`
	MaxRepos     int                `json:"max_repos,omitempty"`
	Unlimited    bool               `json:"unlimited,omitempty"`
	ReasonCode   string             `json:"code,omitempty"`
	QuotaLimited bool               `json:"quota_limited,omitempty"`
	TierRequired bool               `json:"tier_required,omitempty"`
	Message      string             `json:"message,omitempty"`
	Review       *ReviewEntitlement `json:"review,omitempty"`
}

// EntitlementChecker verifies whether a private/internal repository is
// entitled to run the hosted DevCouncil PR Gate.
type EntitlementChecker interface {
	CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error)
}

// ReviewEntitlementChecker verifies whether a repository is entitled to
// dispatch a metered agentic work.review.pr job via `gitpulse-relay`.
type ReviewEntitlementChecker interface {
	CheckReviewEntitlement(ctx context.Context, req EntitlementRequest) (ReviewEntitlement, error)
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
	BaseURL            string
	EndpointPath       string // defaults to /v1/pr-gate/app-authorize
	ReviewEndpointPath string // optional override for CheckReviewEntitlement; defaults to EndpointPath
	ServiceToken       string // shared HMAC secret between devcouncil-app and gitpulse-relay
	HTTPClient         *http.Client
	Now                func() time.Time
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

func (c *RelayEntitlementClient) reviewEndpointPath() string {
	p := strings.TrimSpace(c.ReviewEndpointPath)
	if p == "" {
		return c.endpointPath()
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

// isLoopbackHTTP applies the shared parse-first loopback check: the parsed
// hostname must be loopback and the URL must carry no userinfo.
func isLoopbackHTTP(raw string) bool {
	return prgate.IsLoopbackHTTPURL(raw)
}

type relayAuthorizeResponse struct {
	Allowed        bool               `json:"allowed"`
	Tier           string             `json:"tier"`
	Plan           string             `json:"plan"`
	ReposUsed      int                `json:"repos_used"`
	MaxRepos       int                `json:"max_repos"`
	Unlimited      bool               `json:"unlimited"`
	Reason         string             `json:"reason"`
	Error          string             `json:"error"`
	Code           string             `json:"code"`
	Message        string             `json:"message"`
	QuotaLimited   bool               `json:"quota_limited"`
	TierRequired   bool               `json:"tier_required"`
	Review         *ReviewEntitlement `json:"review,omitempty"`
	ReviewAllowed  bool               `json:"review_allowed,omitempty"`
	BudgetEnvelope *BudgetEnvelope    `json:"budget_envelope,omitempty"`
	EgressConsent  *EgressConsent     `json:"egress_consent,omitempty"`
}

func normalizeReviewEntitlement(parsed relayAuthorizeResponse) *ReviewEntitlement {
	var raw ReviewEntitlement
	switch {
	case parsed.Review != nil:
		raw = *parsed.Review
	case parsed.ReviewAllowed || parsed.BudgetEnvelope != nil || parsed.EgressConsent != nil:
		raw.Allowed = parsed.ReviewAllowed
		if parsed.BudgetEnvelope != nil {
			raw.BudgetEnvelope = *parsed.BudgetEnvelope
		}
		if parsed.EgressConsent != nil {
			raw.EgressConsent = *parsed.EgressConsent
		}
		raw.ReasonCode = sanitizeCode(parsed.Code)
	default:
		return nil
	}
	raw.BudgetEnvelope.EnvelopeToken = strings.TrimSpace(raw.BudgetEnvelope.EnvelopeToken)
	raw.BudgetEnvelope.RunID = strings.TrimSpace(raw.BudgetEnvelope.RunID)
	raw.EgressConsent.Provider = strings.TrimSpace(raw.EgressConsent.Provider)
	raw.ReasonCode = sanitizeCode(raw.ReasonCode)
	if !raw.IsAuthorized() {
		// Fail closed: clear Allowed if any budget or egress invariant is unmet.
		if raw.Allowed {
			if raw.BudgetEnvelope.MaxSpendNanoUSD <= 0 || raw.BudgetEnvelope.EnvelopeToken == "" {
				raw.ReasonCode = "invalid_budget_envelope"
			} else if !raw.EgressConsent.Approved || !IsValidEgressProvider(raw.EgressConsent.Provider) {
				raw.ReasonCode = "invalid_egress_consent"
			}
		}
		raw.Allowed = false
	}
	return &raw
}

func (c *RelayEntitlementClient) postSigned(ctx context.Context, path string, req EntitlementRequest) (int, []byte, error) {
	endpoint, normPath, err := c.endpointFor(path)
	if err != nil {
		return 0, nil, err
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return 0, nil, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return 0, nil, err
	}

	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(c.ServiceToken), http.MethodPost, normPath, ts, payload)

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
		return 0, nil, fmt.Errorf("relay entitlement request: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return resp.StatusCode, nil, err
	}
	return resp.StatusCode, body, nil
}

// CheckPrivateRepo posts the HMAC-signed entitlement check to `gitpulse-relay`
// and fails closed on any non-200 status, malformed response, or missing
// `allowed: true`.
func (c *RelayEntitlementClient) CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error) {
	statusCode, body, err := c.postSigned(ctx, c.endpointPath(), req)
	if err != nil {
		reason := "relay_unreachable"
		if statusCode == 0 && strings.Contains(err.Error(), "not configured") {
			reason = "entitlement_unconfigured"
		}
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: reason,
			Message:    "entitlement service unreachable",
		}, err
	}

	var parsed relayAuthorizeResponse
	decodeErr := json.Unmarshal(body, &parsed)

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

	if statusCode == http.StatusPaymentRequired || statusCode == http.StatusForbidden {
		if code == "" {
			code = "feature_required"
		}
		return EntitlementResult{
			Allowed:      false,
			Tier:         tier,
			ReasonCode:   code,
			TierRequired: true,
			QuotaLimited: parsed.QuotaLimited || strings.Contains(code, "quota"),
		}, nil
	}
	if statusCode == http.StatusTooManyRequests {
		if code == "" {
			code = "pr_gate_quota_exceeded"
		}
		return EntitlementResult{
			Allowed:      false,
			Tier:         tier,
			ReasonCode:   code,
			QuotaLimited: true,
		}, nil
	}
	if statusCode != http.StatusOK {
		if code == "" {
			code = fmt.Sprintf("relay_http_%d", statusCode)
		}
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: code,
		}, fmt.Errorf("relay entitlement returned HTTP %d", statusCode)
	}
	// Error replies above are read best-effort: they deny either way. A 200 is
	// not, because decoding keeps `allowed: true` past a mistyped field.
	if decodeErr != nil {
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: "relay_malformed_response",
			Message:    "entitlement service returned a malformed response",
		}, fmt.Errorf("decode relay entitlement: %w", decodeErr)
	}
	if !parsed.Allowed {
		if code == "" {
			code = "entitlement_denied"
		}
		return EntitlementResult{
			Allowed:      false,
			Tier:         tier,
			ReasonCode:   code,
			QuotaLimited: parsed.QuotaLimited || strings.Contains(code, "quota"),
			TierRequired: parsed.TierRequired || strings.Contains(code, "tier") || strings.Contains(code, "feature"),
		}, nil
	}
	return EntitlementResult{
		Allowed:   true,
		Tier:      tier,
		ReposUsed: parsed.ReposUsed,
		MaxRepos:  parsed.MaxRepos,
		Unlimited: parsed.Unlimited,
		Review:    normalizeReviewEntitlement(parsed),
	}, nil
}

// CheckReviewEntitlement requests metered agentic PR review authorization from
// `gitpulse-relay` and fails closed on any HTTP error, missing/non-positive
// budget envelope, missing envelope_token, or missing/invalid egress_consent.
func (c *RelayEntitlementClient) CheckReviewEntitlement(ctx context.Context, req EntitlementRequest) (ReviewEntitlement, error) {
	req.RequestReview = true
	statusCode, body, err := c.postSigned(ctx, c.reviewEndpointPath(), req)
	if err != nil {
		return ReviewEntitlement{
			Allowed:    false,
			ReasonCode: "relay_unreachable",
			Message:    "review entitlement service unreachable",
		}, err
	}
	if statusCode != http.StatusOK {
		return ReviewEntitlement{
			Allowed:    false,
			ReasonCode: fmt.Sprintf("relay_http_%d", statusCode),
		}, fmt.Errorf("relay review entitlement returned HTTP %d", statusCode)
	}
	var parsed relayAuthorizeResponse
	if err := json.Unmarshal(body, &parsed); err != nil {
		return ReviewEntitlement{
			Allowed:    false,
			ReasonCode: "invalid_response",
		}, fmt.Errorf("decode relay review entitlement: %w", err)
	}
	review := normalizeReviewEntitlement(parsed)
	if review == nil {
		return ReviewEntitlement{
			Allowed:    false,
			ReasonCode: "review_not_entitled",
		}, nil
	}
	return *review, nil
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
