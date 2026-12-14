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
	// DefaultSettlementPath is the HMAC-authenticated two-phase settlement
	// endpoint served by `gitpulse-relay`.
	DefaultSettlementPath = "/v1/pr-gate/app-settle"
	// HeaderAppTimestamp carries the Unix timestamp (seconds) covered by the HMAC.
	HeaderAppTimestamp = "X-DevCouncil-Timestamp"
	// HeaderAppSignature carries `sha256=<hex>` HMAC-SHA256 over the canonical request.
	HeaderAppSignature = "X-DevCouncil-Signature"
	// HeaderMeteredComputeConsent carries the explicit opt-in disclosure version
	// when requesting metered compute authorization.
	HeaderMeteredComputeConsent = "X-Waylode-Metered-Compute-Consent"
	// ReasonCodeMeteredConsentRequired is the fail-closed consent code returned
	// when metered compute opt-in consent has not been granted.
	ReasonCodeMeteredConsentRequired = "metered_compute_consent_required"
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
	DeliveryID           string `json:"delivery_id,omitempty"`
	RequestMetered       bool   `json:"request_metered,omitempty"`
	EstimatedCostNano    uint64 `json:"estimated_cost_nano,omitempty"`
}

// DeterministicEntitlement describes base-plan entitlement for unlimited
// deterministic PR Gate verification (DevMap blast + Manvi static gates).
type DeterministicEntitlement struct {
	Allowed      bool   `json:"allowed"`
	Tier         string `json:"tier,omitempty"`
	ReposUsed    int    `json:"repos_used,omitempty"`
	MaxRepos     int    `json:"max_repos,omitempty"`
	Unlimited    bool   `json:"unlimited,omitempty"`
	ReasonCode   string `json:"code,omitempty"`
	QuotaLimited bool   `json:"quota_limited,omitempty"`
	TierRequired bool   `json:"tier_required,omitempty"`
	Message      string `json:"message,omitempty"`
}

// MeteredAgenticCapability describes optional metered agentic review
// authorization, credit reservation, and signed gpbe_ budget envelope.
type MeteredAgenticCapability struct {
	Allowed         bool   `json:"allowed"`
	ConsentRequired bool   `json:"consent_required,omitempty"`
	CreditExhausted bool   `json:"credit_exhausted,omitempty"`
	ReservationID   string `json:"reservation_id,omitempty"`
	ReservedNano    uint64 `json:"reserved_nano,omitempty"`
	USDCeilingNano  uint64 `json:"usd_ceiling_nano,omitempty"`
	BudgetEnvelope  string `json:"budget_envelope,omitempty"`
	ExpiresAtMs     uint64 `json:"expires_at_ms,omitempty"`
	ReasonCode      string `json:"code,omitempty"`
	Message         string `json:"message,omitempty"`
}

// EntitlementResult is the fail-closed entitlement decision returned by the
// relay or an injected test double, split into deterministic base-plan
// entitlement and optional metered_agentic capability.
type EntitlementResult struct {
	Allowed        bool                      `json:"allowed"`
	Tier           string                    `json:"tier,omitempty"`
	ReposUsed      int                       `json:"repos_used,omitempty"`
	MaxRepos       int                       `json:"max_repos,omitempty"`
	Unlimited      bool                      `json:"unlimited,omitempty"`
	ReasonCode     string                    `json:"code,omitempty"`
	QuotaLimited   bool                      `json:"quota_limited,omitempty"`
	TierRequired   bool                      `json:"tier_required,omitempty"`
	Message        string                    `json:"message,omitempty"`
	Deterministic  *DeterministicEntitlement `json:"deterministic,omitempty"`
	MeteredAgentic *MeteredAgenticCapability `json:"metered_agentic,omitempty"`
}

// EffectiveDeterministic returns the deterministic entitlement block,
// falling back to the legacy flat top-level fields when Deterministic is nil.
func (r EntitlementResult) EffectiveDeterministic() DeterministicEntitlement {
	if r.Deterministic != nil {
		return *r.Deterministic
	}
	return DeterministicEntitlement{
		Allowed:      r.Allowed,
		Tier:         r.Tier,
		ReposUsed:    r.ReposUsed,
		MaxRepos:     r.MaxRepos,
		Unlimited:    r.Unlimited,
		ReasonCode:   r.ReasonCode,
		QuotaLimited: r.QuotaLimited,
		TierRequired: r.TierRequired,
		Message:      r.Message,
	}
}

// DeterministicAllowed reports whether deterministic PR Gate verification is entitled.
func (r EntitlementResult) DeterministicAllowed() bool {
	return r.EffectiveDeterministic().Allowed
}

// MeteredAllowed reports whether metered agentic review is authorized with
// explicit consent, a positive credit ceiling, and a non-empty budget envelope.
func (r EntitlementResult) MeteredAllowed() bool {
	m := r.MeteredAgentic
	if m == nil || !m.Allowed || m.ConsentRequired || m.CreditExhausted {
		return false
	}
	if m.ReasonCode == ReasonCodeMeteredConsentRequired {
		return false
	}
	if strings.TrimSpace(m.BudgetEnvelope) == "" {
		return false
	}
	if m.USDCeilingNano == 0 && m.ReservedNano == 0 {
		return false
	}
	return true
}

// SettlementStatus identifies the terminal state of a two-phase metered reservation.
type SettlementStatus string

const (
	SettlementStatusCompleted SettlementStatus = "completed"
	SettlementStatusFailed    SettlementStatus = "failed"
	SettlementStatusTimedOut  SettlementStatus = "timed_out"
	SettlementStatusReleased  SettlementStatus = "released"
)

// SettlementRequest posts final token usage and nano-USD spend to
// `/v1/pr-gate/app-settle`, keyed idempotently by (delivery_id, head_sha, reservation_id).
type SettlementRequest struct {
	DeliveryID     string           `json:"delivery_id"`
	HeadSHA        string           `json:"head_sha"`
	ReservationID  string           `json:"reservation_id"`
	InstallationID int64            `json:"installation_id,omitempty"`
	RepositoryID   string           `json:"repository_id,omitempty"`
	Status         SettlementStatus `json:"status"`
	InputTokens    uint64           `json:"input_tokens,omitempty"`
	OutputTokens   uint64           `json:"output_tokens,omitempty"`
	SpendNano      uint64           `json:"spend_nano"`
	RetainHold     bool             `json:"retain_hold,omitempty"`
	ReasonCode     string           `json:"reason_code,omitempty"`
}

// SettlementResult is the relay's response to `/v1/pr-gate/app-settle`.
type SettlementResult struct {
	Settled      bool   `json:"settled"`
	Idempotent   bool   `json:"idempotent,omitempty"`
	ChargedNano  uint64 `json:"charged_nano,omitempty"`
	ReleasedNano uint64 `json:"released_nano,omitempty"`
	RetainedNano uint64 `json:"retained_nano,omitempty"`
	ReasonCode   string `json:"code,omitempty"`
}

// EntitlementChecker verifies whether a private/internal repository is
// entitled to run the hosted DevCouncil PR Gate.
type EntitlementChecker interface {
	CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error)
}

// EntitlementSettler settles or releases a two-phase metered reservation with
// `gitpulse-relay`.
type EntitlementSettler interface {
	SettleMeteredRun(ctx context.Context, req SettlementRequest) (SettlementResult, error)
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

// RelayEntitlementClient checks private-repository entitlements and settles
// metered agentic runs against `gitpulse-relay` over HTTPS (or loopback HTTP
// in tests) using an HMAC-SHA256 app service credential.
type RelayEntitlementClient struct {
	BaseURL               string
	EndpointPath          string // defaults to /v1/pr-gate/app-authorize
	SettlementPath        string // defaults to /v1/pr-gate/app-settle
	ServiceToken          string // shared HMAC secret between devcouncil-app and gitpulse-relay
	MeteredComputeConsent string // optional disclosure version sent via X-Waylode-Metered-Compute-Consent
	HTTPClient            *http.Client
	Now                   func() time.Time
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

func (c *RelayEntitlementClient) settlementPath() string {
	p := strings.TrimSpace(c.SettlementPath)
	if p == "" {
		return DefaultSettlementPath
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

func isPaidBaseTier(tier string) bool {
	switch strings.ToLower(strings.TrimSpace(tier)) {
	case "pro", "team", "enterprise":
		return true
	default:
		return false
	}
}

func isMeteredDenialCode(code string) bool {
	switch strings.ToLower(strings.TrimSpace(code)) {
	case ReasonCodeMeteredConsentRequired,
		"grant_cap_reached",
		"metered_credits_exhausted",
		"insufficient_credits",
		"credit_balance_exhausted",
		"metered_budget_exhausted":
		return true
	default:
		return false
	}
}

type wireDeterministic struct {
	Allowed      bool   `json:"allowed"`
	Tier         string `json:"tier"`
	Plan         string `json:"plan"`
	ReposUsed    int    `json:"repos_used"`
	MaxRepos     int    `json:"max_repos"`
	Unlimited    bool   `json:"unlimited"`
	Reason       string `json:"reason"`
	Error        string `json:"error"`
	Code         string `json:"code"`
	Message      string `json:"message"`
	QuotaLimited bool   `json:"quota_limited"`
	TierRequired bool   `json:"tier_required"`
}

type wireMetered struct {
	Allowed         bool   `json:"allowed"`
	ConsentRequired bool   `json:"consent_required"`
	CreditExhausted bool   `json:"credit_exhausted"`
	ReservationID   string `json:"reservation_id"`
	ReservedNano    uint64 `json:"reserved_nano"`
	USDCeilingNano  uint64 `json:"usd_ceiling_nano"`
	BudgetEnvelope  string `json:"budget_envelope"`
	ExpiresAtMs     uint64 `json:"expires_at_ms"`
	Reason          string `json:"reason"`
	Error           string `json:"error"`
	Code            string `json:"code"`
	Message         string `json:"message"`
}

func firstSanitizedCode(candidates ...string) string {
	for _, raw := range candidates {
		if c := sanitizeCode(raw); c != "" {
			return c
		}
	}
	return ""
}

func parseMeteredCapability(raw *wireMetered, fallbackCode string, forceDenied bool) *MeteredAgenticCapability {
	if raw == nil {
		if !forceDenied {
			return nil
		}
		code := sanitizeCode(fallbackCode)
		if code == "" {
			code = "metered_credits_exhausted"
		}
		return &MeteredAgenticCapability{
			Allowed:         false,
			ConsentRequired: code == ReasonCodeMeteredConsentRequired,
			CreditExhausted: code != ReasonCodeMeteredConsentRequired,
			ReasonCode:      code,
		}
	}
	code := firstSanitizedCode(raw.Error, raw.Code, raw.Reason, fallbackCode)
	consentReq := raw.ConsentRequired || code == ReasonCodeMeteredConsentRequired
	creditExh := raw.CreditExhausted || (!consentReq && isMeteredDenialCode(code))
	allowed := raw.Allowed && !forceDenied && !consentReq && !creditExh
	if allowed {
		if strings.TrimSpace(raw.BudgetEnvelope) == "" || (raw.USDCeilingNano == 0 && raw.ReservedNano == 0) {
			allowed = false
			if code == "" {
				code = "metered_envelope_missing"
			}
		}
	}
	if !allowed && code == "" {
		if consentReq {
			code = ReasonCodeMeteredConsentRequired
		} else if creditExh {
			code = "metered_credits_exhausted"
		} else {
			code = "metered_denied"
		}
	}
	return &MeteredAgenticCapability{
		Allowed:         allowed,
		ConsentRequired: consentReq,
		CreditExhausted: creditExh,
		ReservationID:   sanitizeCode(raw.ReservationID),
		ReservedNano:    raw.ReservedNano,
		USDCeilingNano:  raw.USDCeilingNano,
		BudgetEnvelope:  strings.TrimSpace(raw.BudgetEnvelope),
		ExpiresAtMs:     raw.ExpiresAtMs,
		ReasonCode:      code,
		Message:         ScrubBudgetEnvelopes(strings.TrimSpace(raw.Message)),
	}
}

// CheckPrivateRepo posts the HMAC-signed entitlement check to `gitpulse-relay`.
// Base deterministic entitlement fails closed on missing plans, repo quota
// exhaustion, or relay errors. HTTP 402 on the metered lane degrades to
// deterministic-only execution when the base subscription is active.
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
	if consent := strings.TrimSpace(c.MeteredComputeConsent); consent != "" {
		httpReq.Header.Set(HeaderMeteredComputeConsent, consent)
	}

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
		}, fmt.Errorf("relay entitlement request: %s", ScrubBudgetEnvelopes(err.Error()))
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return EntitlementResult{Allowed: false, ReasonCode: "relay_read_error"}, fmt.Errorf("relay entitlement read: %s", ScrubBudgetEnvelopes(err.Error()))
	}

	var parsed struct {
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
		Deterministic  *wireDeterministic `json:"deterministic"`
		MeteredAgentic *wireMetered       `json:"metered_agentic"`
	}
	_ = json.Unmarshal(body, &parsed)

	tier := firstSanitizedCode(parsed.Tier, parsed.Plan)
	if parsed.Deterministic != nil {
		if dt := firstSanitizedCode(parsed.Deterministic.Tier, parsed.Deterministic.Plan); dt != "" {
			tier = dt
		}
	}
	code := firstSanitizedCode(parsed.Error, parsed.Code, parsed.Reason)

	// HTTP 402 (Payment Required) or HTTP 403 with active deterministic base plan
	// degrades to deterministic-only when the denial is scoped to metered compute.
	if resp.StatusCode == http.StatusPaymentRequired || resp.StatusCode == http.StatusForbidden {
		detExplicitAllowed := parsed.Deterministic != nil && parsed.Deterministic.Allowed
		detImplicitAllowed := parsed.Deterministic == nil && resp.StatusCode == http.StatusPaymentRequired &&
			!parsed.TierRequired && !parsed.QuotaLimited &&
			(parsed.Allowed || (parsed.MeteredAgentic != nil && !parsed.MeteredAgentic.Allowed) || (isPaidBaseTier(tier) && isMeteredDenialCode(code)))

		if detExplicitAllowed || detImplicitAllowed {
			det := DeterministicEntitlement{
				Allowed:   true,
				Tier:      tier,
				ReposUsed: parsed.ReposUsed,
				MaxRepos:  parsed.MaxRepos,
				Unlimited: parsed.Unlimited,
			}
			if parsed.Deterministic != nil {
				det.ReposUsed = parsed.Deterministic.ReposUsed
				det.MaxRepos = parsed.Deterministic.MaxRepos
				det.Unlimited = parsed.Deterministic.Unlimited
			}
			if !det.Unlimited && isPaidBaseTier(det.Tier) && det.MaxRepos == 0 {
				det.Unlimited = true
			}
			fallbackMeteredCode := code
			if fallbackMeteredCode == "" {
				fallbackMeteredCode = "metered_credits_exhausted"
			}
			metered := parseMeteredCapability(parsed.MeteredAgentic, fallbackMeteredCode, true)
			return EntitlementResult{
				Allowed:        true,
				Tier:           det.Tier,
				ReposUsed:      det.ReposUsed,
				MaxRepos:       det.MaxRepos,
				Unlimited:      det.Unlimited,
				Deterministic:  &det,
				MeteredAgentic: metered,
			}, nil
		}

		detCode := code
		if parsed.Deterministic != nil {
			if dc := firstSanitizedCode(parsed.Deterministic.Error, parsed.Deterministic.Code, parsed.Deterministic.Reason); dc != "" {
				detCode = dc
			}
		}
		if detCode == "" {
			detCode = "feature_required"
		}
		quotaLimited := parsed.QuotaLimited || strings.Contains(detCode, "quota")
		if parsed.Deterministic != nil && parsed.Deterministic.QuotaLimited {
			quotaLimited = true
		}
		det := DeterministicEntitlement{
			Allowed:      false,
			Tier:         tier,
			ReasonCode:   detCode,
			TierRequired: true,
			QuotaLimited: quotaLimited,
		}
		return EntitlementResult{
			Allowed:        false,
			Tier:           tier,
			ReasonCode:     detCode,
			TierRequired:   true,
			QuotaLimited:   quotaLimited,
			Deterministic:  &det,
			MeteredAgentic: parseMeteredCapability(parsed.MeteredAgentic, detCode, true),
		}, nil
	}
	if resp.StatusCode == http.StatusTooManyRequests {
		if code == "" {
			code = "pr_gate_quota_exceeded"
		}
		det := DeterministicEntitlement{
			Allowed:      false,
			Tier:         tier,
			ReasonCode:   code,
			QuotaLimited: true,
		}
		return EntitlementResult{
			Allowed:       false,
			Tier:          tier,
			ReasonCode:    code,
			QuotaLimited:  true,
			Deterministic: &det,
		}, nil
	}
	if resp.StatusCode != http.StatusOK {
		if code == "" {
			code = fmt.Sprintf("relay_http_%d", resp.StatusCode)
		}
		det := DeterministicEntitlement{
			Allowed:    false,
			ReasonCode: code,
		}
		return EntitlementResult{
			Allowed:       false,
			ReasonCode:    code,
			Deterministic: &det,
		}, fmt.Errorf("relay entitlement returned HTTP %d", resp.StatusCode)
	}

	// HTTP 200: parse split `deterministic` + `metered_agentic` blocks (with legacy fallback).
	var det DeterministicEntitlement
	if parsed.Deterministic != nil {
		detCode := firstSanitizedCode(parsed.Deterministic.Error, parsed.Deterministic.Code, parsed.Deterministic.Reason, code)
		det = DeterministicEntitlement{
			Allowed:      parsed.Deterministic.Allowed,
			Tier:         tier,
			ReposUsed:    parsed.Deterministic.ReposUsed,
			MaxRepos:     parsed.Deterministic.MaxRepos,
			Unlimited:    parsed.Deterministic.Unlimited,
			ReasonCode:   detCode,
			QuotaLimited: parsed.Deterministic.QuotaLimited || strings.Contains(detCode, "quota"),
			TierRequired: parsed.Deterministic.TierRequired || strings.Contains(detCode, "tier") || strings.Contains(detCode, "feature"),
			Message:      ScrubBudgetEnvelopes(strings.TrimSpace(parsed.Deterministic.Message)),
		}
	} else {
		det = DeterministicEntitlement{
			Allowed:      parsed.Allowed,
			Tier:         tier,
			ReposUsed:    parsed.ReposUsed,
			MaxRepos:     parsed.MaxRepos,
			Unlimited:    parsed.Unlimited,
			ReasonCode:   code,
			QuotaLimited: parsed.QuotaLimited || strings.Contains(code, "quota"),
			TierRequired: parsed.TierRequired || strings.Contains(code, "tier") || strings.Contains(code, "feature"),
			Message:      ScrubBudgetEnvelopes(strings.TrimSpace(parsed.Message)),
		}
	}

	if !det.Allowed {
		if det.ReasonCode == "" {
			det.ReasonCode = "entitlement_denied"
		}
		return EntitlementResult{
			Allowed:        false,
			Tier:           det.Tier,
			ReasonCode:     det.ReasonCode,
			QuotaLimited:   det.QuotaLimited,
			TierRequired:   det.TierRequired,
			Message:        det.Message,
			Deterministic:  &det,
			MeteredAgentic: parseMeteredCapability(parsed.MeteredAgentic, det.ReasonCode, true),
		}, nil
	}

	metered := parseMeteredCapability(parsed.MeteredAgentic, "", false)
	return EntitlementResult{
		Allowed:        true,
		Tier:           det.Tier,
		ReposUsed:      det.ReposUsed,
		MaxRepos:       det.MaxRepos,
		Unlimited:      det.Unlimited,
		Deterministic:  &det,
		MeteredAgentic: metered,
	}, nil
}

// SettleMeteredRun posts final token usage and nano-USD spend (or hold release
// / conservative retention) to `/v1/pr-gate/app-settle`, authenticated with
// HMAC-SHA256 and keyed idempotently by (delivery_id, head_sha, reservation_id).
func (c *RelayEntitlementClient) SettleMeteredRun(ctx context.Context, req SettlementRequest) (SettlementResult, error) {
	if strings.TrimSpace(req.DeliveryID) == "" || strings.TrimSpace(req.HeadSHA) == "" || strings.TrimSpace(req.ReservationID) == "" {
		return SettlementResult{}, errors.New("settlement requires delivery_id, head_sha, and reservation_id")
	}
	endpoint, path, err := c.endpointFor(c.settlementPath())
	if err != nil {
		return SettlementResult{}, err
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return SettlementResult{}, fmt.Errorf("marshal settlement request: %w", err)
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return SettlementResult{}, fmt.Errorf("build settlement request: %w", err)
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
		return SettlementResult{ReasonCode: "relay_unreachable"}, fmt.Errorf("relay settlement request: %s", ScrubBudgetEnvelopes(err.Error()))
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return SettlementResult{ReasonCode: "relay_read_error"}, fmt.Errorf("relay settlement read: %s", ScrubBudgetEnvelopes(err.Error()))
	}

	var parsed struct {
		Settled      bool   `json:"settled"`
		Idempotent   bool   `json:"idempotent"`
		ChargedNano  uint64 `json:"charged_nano"`
		ReleasedNano uint64 `json:"released_nano"`
		RetainedNano uint64 `json:"retained_nano"`
		Error        string `json:"error"`
		Code         string `json:"code"`
		Reason       string `json:"reason"`
	}
	_ = json.Unmarshal(body, &parsed)
	code := firstSanitizedCode(parsed.Error, parsed.Code, parsed.Reason)

	if resp.StatusCode != http.StatusOK {
		if code == "" {
			code = fmt.Sprintf("relay_http_%d", resp.StatusCode)
		}
		return SettlementResult{
			Settled:    false,
			ReasonCode: code,
		}, fmt.Errorf("relay settlement returned HTTP %d (%s)", resp.StatusCode, code)
	}
	return SettlementResult{
		Settled:      parsed.Settled,
		Idempotent:   parsed.Idempotent,
		ChargedNano:  parsed.ChargedNano,
		ReleasedNano: parsed.ReleasedNano,
		RetainedNano: parsed.RetainedNano,
		ReasonCode:   code,
	}, nil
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
