package repocache

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// HTTPStatusError is returned when the repo-cache service rejects a request
// with a non-200 HTTP status code.
type HTTPStatusError struct {
	Operation  string
	StatusCode int
	ErrorCode  string
}

func (e *HTTPStatusError) Error() string {
	if e == nil {
		return ""
	}
	if e.ErrorCode != "" {
		return fmt.Sprintf("repo-cache %s failed (HTTP %d: %s)", e.Operation, e.StatusCode, e.ErrorCode)
	}
	return fmt.Sprintf("repo-cache %s failed (HTTP %d)", e.Operation, e.StatusCode)
}

func validateRepoCacheBaseURL(raw string) (string, error) {
	base := strings.TrimRight(strings.TrimSpace(raw), "/")
	if base == "" {
		return "", errors.New("repo-cache URL is not configured")
	}
	u, err := url.Parse(base)
	if err != nil || u.Scheme == "" || u.Host == "" {
		return "", fmt.Errorf("invalid repo-cache URL %q", base)
	}
	if u.User != nil {
		return "", errors.New("repo-cache URL must not contain embedded credentials")
	}
	if u.Scheme != "https" && !prgate.IsLoopbackHTTPURL(base) {
		return "", errors.New("repo-cache URL must use https://")
	}
	return base, nil
}

func normalizeEndpointPath(raw, fallback string) string {
	p := strings.TrimSpace(raw)
	if p == "" {
		p = fallback
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return p
}

func parseErrorCode(body []byte) string {
	var payload struct {
		Error string `json:"error"`
	}
	if err := json.Unmarshal(body, &payload); err == nil {
		return strings.TrimSpace(payload.Error)
	}
	return ""
}

// noRedirectClient returns a copy of c, or a default client when c is nil, that
// never follows a redirect. A followed 307 or 308 would send the signed request,
// with the lease or install token in its body, to an address nobody configured.
// c itself is left as the caller built it.
func noRedirectClient(c *http.Client) *http.Client {
	guarded := http.Client{Timeout: 2 * time.Minute}
	if c != nil {
		guarded = *c
	}
	guarded.CheckRedirect = func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	}
	return &guarded
}

// HTTPClient is the HMAC-authenticated ingress client used by `devcouncil-app`
// to refresh warm bare mirrors in the sandboxed repo-cache service and obtain
// single-job checkout lease tokens for `manvi-review-worker`.
type HTTPClient struct {
	BaseURL          string
	SyncAndLeasePath string
	IngressSecret    string
	HTTPClient       *http.Client
	Now              func() time.Time
}

func (c *HTTPClient) resolveSyncEndpoint() (string, string, error) {
	base, err := validateRepoCacheBaseURL(c.BaseURL)
	if err != nil {
		return "", "", err
	}
	if strings.TrimSpace(c.IngressSecret) == "" {
		return "", "", errors.New("repo-cache ingress HMAC secret is not configured")
	}
	p := normalizeEndpointPath(c.SyncAndLeasePath, DefaultSyncAndLeasePath)
	return base + p, p, nil
}

// SyncAndLease updates the tenant-isolated mirror for req and returns a
// short-lived HMAC-signed checkout lease token.
func (c *HTTPClient) SyncAndLease(ctx context.Context, req SyncAndLeaseRequest) (SyncAndLeaseResponse, error) {
	endpoint, path, err := c.resolveSyncEndpoint()
	if err != nil {
		return SyncAndLeaseResponse{}, err
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return SyncAndLeaseResponse{}, fmt.Errorf("marshal sync-and-lease request: %w", err)
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return SyncAndLeaseResponse{}, err
	}
	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeHMACSignature(strings.TrimSpace(c.IngressSecret), http.MethodPost, path, ts, payload)
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	httpReq.Header.Set(HeaderTimestamp, ts)
	httpReq.Header.Set(HeaderSignature, sig)

	resp, err := noRedirectClient(c.HTTPClient).Do(httpReq)
	if err != nil {
		return SyncAndLeaseResponse{}, fmt.Errorf("repo-cache sync-and-lease request: %w", err)
	}
	defer resp.Body.Close()

	raw, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return SyncAndLeaseResponse{}, fmt.Errorf("read repo-cache sync-and-lease response: %w", err)
	}
	if resp.StatusCode != http.StatusOK {
		return SyncAndLeaseResponse{}, fmt.Errorf("repo-cache sync-and-lease failed (HTTP %d)", resp.StatusCode)
	}
	var out SyncAndLeaseResponse
	if err := json.Unmarshal(raw, &out); err != nil {
		return SyncAndLeaseResponse{}, fmt.Errorf("decode repo-cache sync-and-lease response: %w", err)
	}
	if strings.TrimSpace(out.LeaseToken) == "" {
		return SyncAndLeaseResponse{}, errors.New("repo-cache sync-and-lease returned empty lease_token")
	}
	return out, nil
}

// WorkerClient is the HMAC-authenticated worker client used by
// `manvi-review-worker` to redeem checkout lease tokens from
// `devcouncil-repocache` for read-only checkout archives.
//
// A worker host holds WorkerSecret only. The lease and ingress secrets mint
// leases and refresh mirrors, so they never belong here. A lease token is not
// single-use: whoever holds it and WorkerSecret can redeem it again until it
// expires (MaxCheckoutLeaseTTL), so keep it out of logs and out of the checkout.
type WorkerClient struct {
	BaseURL       string
	RedeemPath    string
	WorkerSecret  string
	HTTPClient    *http.Client
	Now           func() time.Time
	ExtractLimits ExtractLimits
}

func (c *WorkerClient) resolveRedeemEndpoint() (string, string, error) {
	base, err := validateRepoCacheBaseURL(c.BaseURL)
	if err != nil {
		return "", "", err
	}
	if strings.TrimSpace(c.WorkerSecret) == "" {
		return "", "", errors.New("repo-cache worker HMAC secret is not configured")
	}
	p := normalizeEndpointPath(c.RedeemPath, DefaultRedeemPath)
	return base + p, p, nil
}

// RedeemCheckout posts req to the repo-cache redeem endpoint with WorkerSecret
// HMAC headers and extracts the returned gzip-compressed tar archive into the
// empty directory destDir using ExtractCheckoutArchive.
func (c *WorkerClient) RedeemCheckout(ctx context.Context, req RedeemCheckoutRequest, destDir string) (ExtractResult, error) {
	if c == nil {
		return ExtractResult{}, errors.New("repo-cache worker client is nil")
	}
	endpoint, path, err := c.resolveRedeemEndpoint()
	if err != nil {
		return ExtractResult{}, err
	}
	if strings.TrimSpace(req.LeaseToken) == "" {
		return ExtractResult{}, errors.New("checkout lease token is required")
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("marshal redeem request: %w", err)
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return ExtractResult{}, err
	}
	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeHMACSignature(strings.TrimSpace(c.WorkerSecret), http.MethodPost, path, ts, payload)
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/gzip")
	httpReq.Header.Set("User-Agent", "manvi-review-worker")
	httpReq.Header.Set(HeaderTimestamp, ts)
	httpReq.Header.Set(HeaderSignature, sig)

	resp, err := noRedirectClient(c.HTTPClient).Do(httpReq)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("repo-cache redeem request: %w", err)
	}
	defer func() { _ = resp.Body.Close() }()

	if resp.StatusCode != http.StatusOK {
		errBody, _ := io.ReadAll(io.LimitReader(resp.Body, 16*1024))
		return ExtractResult{}, &HTTPStatusError{
			Operation:  "redeem",
			StatusCode: resp.StatusCode,
			ErrorCode:  parseErrorCode(errBody),
		}
	}

	res, err := ExtractCheckoutArchive(resp.Body, destDir, c.ExtractLimits)
	if err != nil {
		return ExtractResult{}, fmt.Errorf("extract redeemed checkout archive: %w", err)
	}
	res.LeaseID = strings.TrimSpace(resp.Header.Get("X-DevCouncil-Lease-ID"))
	return res, nil
}
