package repocache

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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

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
	base := strings.TrimRight(strings.TrimSpace(c.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("repo-cache URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !prgate.IsLoopbackHTTPURL(base) {
		return "", "", errors.New("repo-cache URL must use https://")
	}
	if strings.TrimSpace(c.IngressSecret) == "" {
		return "", "", errors.New("repo-cache ingress HMAC secret is not configured")
	}
	p := strings.TrimSpace(c.SyncAndLeasePath)
	if p == "" {
		p = DefaultSyncAndLeasePath
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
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

	client := c.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 2 * time.Minute}
	}
	resp, err := client.Do(httpReq)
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
