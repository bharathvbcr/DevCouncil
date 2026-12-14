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
	"net/url"
	"strconv"
	"strings"
	"time"
)

const (
	// DefaultEntitlementPath is the HMAC-authenticated app entitlement endpoint
	// served by `gitpulse-relay` (locked cross-repo contract #74).
	DefaultEntitlementPath = "/v1/pr-gate/app-authorize"
	// HeaderAppTimestamp carries the Unix timestamp (seconds) covered by the HMAC.
	HeaderAppTimestamp = "X-DevCouncil-Timestamp"
	// HeaderAppSignature carries `sha256=<hex>` HMAC-SHA256 over the canonical request.
	HeaderAppSignature = "X-DevCouncil-Signature"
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
}

// EntitlementResult is the fail-closed entitlement decision returned by the
// relay or an injected test double.
type EntitlementResult struct {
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

// EntitlementChecker verifies whether a private/internal repository is
// entitled to run the hosted DevCouncil PR Gate.
type EntitlementChecker interface {
	CheckPrivateRepo(ctx context.Context, req EntitlementRequest) (EntitlementResult, error)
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
	EndpointPath string // defaults to /v1/pr-gate/entitlement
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

func (c *RelayEntitlementClient) endpoint() (string, string, error) {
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
	p := c.endpointPath()
	return base + p, p, nil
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

	if resp.StatusCode == http.StatusPaymentRequired || resp.StatusCode == http.StatusForbidden {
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
	if resp.StatusCode == http.StatusTooManyRequests {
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
	if resp.StatusCode != http.StatusOK {
		if code == "" {
			code = fmt.Sprintf("relay_http_%d", resp.StatusCode)
		}
		return EntitlementResult{
			Allowed:    false,
			ReasonCode: code,
		}, fmt.Errorf("relay entitlement returned HTTP %d", resp.StatusCode)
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

// ActionsOIDCPath is the GitHub Actions OIDC authorization endpoint served by
// `gitpulse-relay`.
const ActionsOIDCPath = "/v1/pr-gate/authorize"

// ActionsOIDCConfig configures AuthorizeActionsOIDC.
type ActionsOIDCConfig struct {
	RelayURL         string
	Audience         string
	OIDCRequestURL   string
	OIDCRequestToken string
	HTTPClient       *http.Client
}

// AuthorizeActionsOIDC fetches a GitHub Actions OIDC token in memory (no temp
// files) and POSTs it to `<RelayURL>/v1/pr-gate/authorize` over HTTPS. It fails
// closed on non-HTTPS URLs, malformed tokens, network errors, non-200 HTTP
// responses, or responses that do not confirm `allowed: true`.
func AuthorizeActionsOIDC(ctx context.Context, cfg ActionsOIDCConfig) error {
	baseURL := strings.TrimRight(strings.TrimSpace(cfg.RelayURL), "/")
	if err := validateHTTPSURL(baseURL); err != nil {
		return errors.New("relay-url must be a valid https:// URL")
	}

	oidcReqURL := strings.TrimSpace(cfg.OIDCRequestURL)
	oidcReqToken := cfg.OIDCRequestToken
	if oidcReqURL == "" || oidcReqToken == "" {
		return errors.New("OIDC token environment unavailable (add 'id-token: write' permission to authorize private repositories)")
	}
	if err := validateHTTPSURL(oidcReqURL); err != nil {
		return errors.New("ACTIONS_ID_TOKEN_REQUEST_URL must be a valid https:// URL")
	}
	if strings.ContainsAny(oidcReqToken, "\r\n\"\\") {
		return errors.New("malformed ACTIONS_ID_TOKEN_REQUEST_TOKEN")
	}

	audience := strings.TrimSpace(cfg.Audience)
	if audience == "" {
		audience = baseURL
	}

	sep := "?"
	if strings.Contains(oidcReqURL, "?") {
		sep = "&"
	}
	fullOIDCURL := oidcReqURL + sep + "audience=" + url.QueryEscape(audience)

	client := cfg.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 15 * time.Second}
	}

	oidcReq, err := http.NewRequestWithContext(ctx, http.MethodGet, fullOIDCURL, nil)
	if err != nil {
		return errors.New("failed to construct GitHub Actions OIDC request")
	}
	oidcReq.Header.Set("Authorization", "bearer "+oidcReqToken)
	oidcReq.Header.Set("Accept", "application/json; api-version=2.0")

	oidcResp, err := client.Do(oidcReq)
	if err != nil {
		return errors.New("failed to request GitHub Actions OIDC token")
	}
	oidcBody, readErr := io.ReadAll(io.LimitReader(oidcResp.Body, 256*1024))
	oidcResp.Body.Close()
	if readErr != nil || oidcResp.StatusCode != http.StatusOK {
		return errors.New("failed to request GitHub Actions OIDC token")
	}

	var oidcPayload struct {
		Value string `json:"value"`
	}
	if err := json.Unmarshal(oidcBody, &oidcPayload); err != nil || strings.TrimSpace(oidcPayload.Value) == "" {
		return errors.New("GitHub Actions OIDC response did not contain a token")
	}

	authPayload, err := json.Marshal(struct {
		OIDCToken string `json:"oidc_token"`
	}{OIDCToken: oidcPayload.Value})
	if err != nil {
		return errors.New("failed to encode relay authorization request")
	}

	relayReq, err := http.NewRequestWithContext(ctx, http.MethodPost, baseURL+ActionsOIDCPath, bytes.NewReader(authPayload))
	if err != nil {
		return errors.New("failed to construct relay authorization request")
	}
	relayReq.Header.Set("Content-Type", "application/json")
	relayReq.Header.Set("Accept", "application/json")
	relayReq.Header.Set("User-Agent", "devcouncil-pr-gate")

	relayResp, err := client.Do(relayReq)
	if err != nil {
		return errors.New("relay authorization request failed (network error)")
	}
	relayBody, relayReadErr := io.ReadAll(io.LimitReader(relayResp.Body, 256*1024))
	relayResp.Body.Close()
	if relayReadErr != nil {
		return errors.New("relay authorization response read failed")
	}

	if relayResp.StatusCode != http.StatusOK {
		var errPayload struct {
			Error string `json:"error"`
			Code  string `json:"code"`
		}
		_ = json.Unmarshal(relayBody, &errPayload)
		errCode := sanitizeCode(errPayload.Error)
		if errCode == "" {
			errCode = sanitizeCode(errPayload.Code)
		}
		if errCode == "" {
			errCode = "unauthorized"
		}
		return fmt.Errorf("private repository authorization denied by relay (HTTP %d: %s)", relayResp.StatusCode, errCode)
	}

	var authResp struct {
		Allowed *bool `json:"allowed"`
	}
	if err := json.Unmarshal(relayBody, &authResp); err != nil || authResp.Allowed == nil || !*authResp.Allowed {
		return errors.New("relay authorization response did not confirm allowed=true")
	}
	return nil
}

func validateHTTPSURL(raw string) error {
	if raw == "" || strings.ContainsAny(raw, " \t\r\n") {
		return errors.New("empty or contains whitespace")
	}
	u, err := url.Parse(raw)
	if err != nil || u.Scheme != "https" || u.Host == "" {
		return errors.New("must be https:// with non-empty host")
	}
	return nil
}
