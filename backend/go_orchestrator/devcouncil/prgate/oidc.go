package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"
)

const (
	// DefaultOIDCAuthorizePath is the GitPulse Relay endpoint that authorizes
	// private-repository runs via a GitHub Actions OIDC token.
	DefaultOIDCAuthorizePath = "/v1/pr-gate/authorize"

	maxOIDCResponseBytes = 256 * 1024
)

// OIDCAuthConfig holds the parameters for private-repository OIDC authorization
// against GitPulse Relay.
type OIDCAuthConfig struct {
	RelayURL       string
	Audience       string
	RepoVisibility string
	RepoPrivate    string
	RequestURL     string
	RequestToken   string
	HTTPClient     *http.Client
}

// OIDCAuthResult describes the outcome of AuthorizeOIDC.
type OIDCAuthResult struct {
	Bypassed bool
	Allowed  bool
}

// IsPublicRepo reports whether the repository metadata indicates a public
// repository that must always bypass relay authorization (free tier).
func IsPublicRepo(visibility, private string) bool {
	vis := strings.ToLower(strings.TrimSpace(visibility))
	priv := strings.ToLower(strings.TrimSpace(private))
	return vis == "public" || (vis == "" && priv == "false")
}

// AuthorizeOIDC fetches a GitHub Actions OIDC token and verifies private
// repository entitlement against GitPulse Relay. Public repositories always
// bypass relay authorization. Any network, HTTP, or schema error fails closed.
func AuthorizeOIDC(ctx context.Context, cfg OIDCAuthConfig) (OIDCAuthResult, error) {
	if IsPublicRepo(cfg.RepoVisibility, cfg.RepoPrivate) {
		return OIDCAuthResult{Bypassed: true, Allowed: true}, nil
	}

	baseURL, err := validateHTTPSOrLoopbackURL(cfg.RelayURL, "relay-url")
	if err != nil {
		return OIDCAuthResult{}, err
	}

	reqURLRaw := strings.TrimSpace(cfg.RequestURL)
	reqToken := cfg.RequestToken
	if reqURLRaw == "" || reqToken == "" {
		return OIDCAuthResult{}, errors.New("OIDC token environment unavailable (add 'id-token: write' permission to authorize private repositories)")
	}
	if strings.ContainsAny(reqToken, "\r\n\"\\") {
		return OIDCAuthResult{}, errors.New("malformed ACTIONS_ID_TOKEN_REQUEST_TOKEN")
	}
	if _, err := validateHTTPSOrLoopbackURL(reqURLRaw, "ACTIONS_ID_TOKEN_REQUEST_URL"); err != nil {
		return OIDCAuthResult{}, err
	}

	audience := strings.TrimSpace(cfg.Audience)
	if audience == "" {
		audience = baseURL
	}

	sep := "?"
	if strings.Contains(reqURLRaw, "?") {
		sep = "&"
	}
	oidcEndpoint := reqURLRaw + sep + "audience=" + url.QueryEscape(audience)

	var noRedirect http.Client
	if cfg.HTTPClient != nil {
		noRedirect = *cfg.HTTPClient
	} else {
		noRedirect = http.Client{Timeout: 15 * time.Second}
	}
	// Both requests carry credentials (the Actions request token, then the
	// OIDC token in the relay body); never replay them to a redirect target.
	// A 3xx then fails closed through the non-2xx paths below.
	noRedirect.CheckRedirect = func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	}
	client := &noRedirect

	oidcReq, err := http.NewRequestWithContext(ctx, http.MethodGet, oidcEndpoint, nil)
	if err != nil {
		return OIDCAuthResult{}, fmt.Errorf("build OIDC token request: %w", err)
	}
	oidcReq.Header.Set("Authorization", "bearer "+reqToken)
	oidcReq.Header.Set("Accept", "application/json; api-version=2.0")
	oidcReq.Header.Set("User-Agent", "devcouncil-pr-gate")

	oidcResp, err := client.Do(oidcReq)
	if err != nil {
		return OIDCAuthResult{}, errors.New("failed to request GitHub Actions OIDC token")
	}
	defer oidcResp.Body.Close()

	oidcBody, err := io.ReadAll(io.LimitReader(oidcResp.Body, maxOIDCResponseBytes))
	if err != nil {
		return OIDCAuthResult{}, errors.New("failed to read GitHub Actions OIDC token response")
	}
	if oidcResp.StatusCode < 200 || oidcResp.StatusCode >= 300 {
		return OIDCAuthResult{}, fmt.Errorf("failed to request GitHub Actions OIDC token (HTTP %d)", oidcResp.StatusCode)
	}

	var tokenPayload struct {
		Value string `json:"value"`
	}
	if err := json.Unmarshal(oidcBody, &tokenPayload); err != nil || strings.TrimSpace(tokenPayload.Value) == "" {
		return OIDCAuthResult{}, errors.New("GitHub Actions OIDC response did not contain a token")
	}

	authBody, err := json.Marshal(struct {
		OIDCToken string `json:"oidc_token"`
	}{
		OIDCToken: tokenPayload.Value,
	})
	if err != nil {
		return OIDCAuthResult{}, fmt.Errorf("marshal relay authorization request: %w", err)
	}

	authReq, err := http.NewRequestWithContext(ctx, http.MethodPost, baseURL+DefaultOIDCAuthorizePath, bytes.NewReader(authBody))
	if err != nil {
		return OIDCAuthResult{}, fmt.Errorf("build relay authorization request: %w", err)
	}
	authReq.Header.Set("Content-Type", "application/json")
	authReq.Header.Set("Accept", "application/json")
	authReq.Header.Set("User-Agent", "devcouncil-pr-gate")

	authResp, err := client.Do(authReq)
	if err != nil {
		return OIDCAuthResult{}, errors.New("relay authorization request failed (network error)")
	}
	defer authResp.Body.Close()

	respBody, err := io.ReadAll(io.LimitReader(authResp.Body, maxOIDCResponseBytes))
	if err != nil {
		return OIDCAuthResult{}, errors.New("relay authorization response read failed")
	}

	if authResp.StatusCode != http.StatusOK {
		var errResp struct {
			Error string `json:"error"`
			Code  string `json:"code"`
		}
		_ = json.Unmarshal(respBody, &errResp)
		code := sanitizeCode(errResp.Error)
		if code == "" {
			code = sanitizeCode(errResp.Code)
		}
		if code == "" {
			code = "unauthorized"
		}
		return OIDCAuthResult{}, fmt.Errorf("private repository authorization denied by relay (HTTP %d: %s)", authResp.StatusCode, code)
	}

	var okResp struct {
		Allowed *bool `json:"allowed"`
	}
	if err := json.Unmarshal(respBody, &okResp); err != nil || okResp.Allowed == nil || !*okResp.Allowed {
		return OIDCAuthResult{}, errors.New("relay authorization response did not confirm allowed=true")
	}

	return OIDCAuthResult{Allowed: true}, nil
}

func validateHTTPSOrLoopbackURL(raw, fieldName string) (string, error) {
	trimmed := strings.TrimRight(strings.TrimSpace(raw), "/")
	if trimmed == "" || strings.ContainsAny(trimmed, " \t\r\n#") {
		return "", fmt.Errorf("%s must be a valid https:// URL", fieldName)
	}
	// Parse first: the scheme and loopback checks apply to the host the HTTP
	// client will dial, never to a raw prefix that userinfo can forge.
	parsed, err := url.Parse(trimmed)
	if err != nil || parsed.Opaque != "" || parsed.User != nil || parsed.Hostname() == "" {
		return "", fmt.Errorf("%s must be a valid https:// URL", fieldName)
	}
	if !strings.HasPrefix(trimmed, "https://") && !IsLoopbackHTTPURL(trimmed) {
		return "", fmt.Errorf("%s must be a valid https:// URL", fieldName)
	}
	return trimmed, nil
}

// IsLoopbackHTTPURL reports whether raw is a cleartext http:// URL whose parsed
// hostname is exactly 127.0.0.1, ::1 or localhost, with no userinfo.
func IsLoopbackHTTPURL(raw string) bool {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.Scheme != "http" || parsed.Opaque != "" || parsed.User != nil {
		return false
	}
	switch parsed.Hostname() {
	case "127.0.0.1", "::1", "localhost":
		return true
	}
	return false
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
