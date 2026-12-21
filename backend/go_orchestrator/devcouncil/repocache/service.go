package repocache

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// HeaderTimestamp carries the Unix timestamp (seconds) covered by HMAC-SHA256.
	HeaderTimestamp = "X-DevCouncil-Timestamp"
	// HeaderSignature carries `sha256=<hex>` HMAC-SHA256 over the canonical request.
	HeaderSignature = "X-DevCouncil-Signature"

	// DefaultSyncAndLeasePath is the ingress endpoint used by `devcouncil-app`
	// to refresh a warm bare mirror and mint a single-job checkout lease token.
	DefaultSyncAndLeasePath = "/v1/repo-cache/sync-and-lease"

	// DefaultRedeemPath is the worker endpoint used by `manvi-review-worker`
	// to redeem a checkout lease token for a read-only checkout archive.
	DefaultRedeemPath = "/v1/repo-cache/redeem"

	// DefaultMaxSkew bounds acceptable HMAC timestamp clock skew.
	DefaultMaxSkew = 5 * time.Minute

	maxRequestBodyBytes = 1 << 20 // 1 MiB
)

// SyncAndLeaseRequest is posted by `devcouncil-app` over the authenticated
// ingress boundary to update a warm bare mirror and mint a checkout lease.
type SyncAndLeaseRequest struct {
	JobID          string `json:"job_id,omitempty"`
	InstallationID int64  `json:"installation_id"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	CloneURL       string `json:"clone_url"`
	InstallToken   string `json:"install_token,omitempty"`
	BaseSHA        string `json:"base_sha"`
	HeadSHA        string `json:"head_sha"`
	TTLSeconds     int64  `json:"ttl_seconds,omitempty"`
}

// SyncAndLeaseResponse returns the minted short-lived checkout lease token.
type SyncAndLeaseResponse struct {
	LeaseToken string `json:"lease_token"`
	LeaseID    string `json:"lease_id"`
	ExpiresAt  string `json:"expires_at"`
}

// RedeemCheckoutRequest is posted by `manvi-review-worker` to redeem a
// checkout lease token for a read-only checkout archive (and optional BaseSHA
// DevMap snapshot).
type RedeemCheckoutRequest struct {
	LeaseToken      string `json:"lease_token"`
	InstallationID  int64  `json:"installation_id"`
	Owner           string `json:"owner"`
	Repo            string `json:"repo"`
	BaseSHA         string `json:"base_sha"`
	HeadSHA         string `json:"head_sha"`
	IncludeSnapshot bool   `json:"include_snapshot,omitempty"`
	DevMapVersion   string `json:"devmap_version,omitempty"`
	SchemaVersion   int    `json:"schema_version,omitempty"`
}

// ComputeHMACSignature computes the canonical HMAC-SHA256 signature matching
// `prgateapp.ComputeAppServiceSignature` and `relayworker.ComputeRelaySignature`:
//
//	sha256=<hex(HMAC-SHA256(secret, method "\n" path "\n" timestamp "\n" hex(sha256(body))))>
func ComputeHMACSignature(secret, method, path, timestamp string, body []byte) string {
	bodySum := sha256.Sum256(body)
	canonical := method + "\n" + path + "\n" + timestamp + "\n" + hex.EncodeToString(bodySum[:])
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write([]byte(canonical))
	return "sha256=" + hex.EncodeToString(mac.Sum(nil))
}

// VerifyHMACSignature validates an incoming canonical HMAC-SHA256 signature in
// constant time.
func VerifyHMACSignature(secret, method, path, timestamp string, body []byte, sigHeader string) bool {
	if strings.TrimSpace(secret) == "" || strings.TrimSpace(timestamp) == "" {
		return false
	}
	expected := ComputeHMACSignature(strings.TrimSpace(secret), method, path, strings.TrimSpace(timestamp), body)
	return hmac.Equal([]byte(expected), []byte(strings.TrimSpace(sigHeader)))
}

// ServiceConfig configures the sandboxed repo-cache HTTP service.
type ServiceConfig struct {
	Mirrors       *RepoCacheManager
	Snapshots     *SnapshotCache
	IngressSecret string // HMAC secret shared with devcouncil-app
	WorkerSecret  string // HMAC secret shared with manvi-review-worker
	LeaseSecret   string // HMAC secret used to sign/verify checkout lease tokens
	MaxSkew       time.Duration
	Now           func() time.Time
}

// Service exposes the HMAC-authenticated internal HTTP API for updating warm
// bare mirrors, minting short-lived checkout leases, and serving read-only
// checkout archives (and optional BaseSHA DevMap snapshots) to stateless workers.
type Service struct {
	cfg ServiceConfig
}

// NewService validates cfg fail-closed and constructs a repo-cache Service.
func NewService(cfg ServiceConfig) (*Service, error) {
	if cfg.Mirrors == nil {
		return nil, errors.New("repo-cache service requires RepoCacheManager")
	}
	if strings.TrimSpace(cfg.IngressSecret) == "" {
		return nil, errors.New("repo-cache service requires IngressSecret (fail-closed)")
	}
	if strings.TrimSpace(cfg.WorkerSecret) == "" {
		return nil, errors.New("repo-cache service requires WorkerSecret (fail-closed)")
	}
	if strings.TrimSpace(cfg.LeaseSecret) == "" {
		return nil, errors.New("repo-cache service requires LeaseSecret (fail-closed)")
	}
	if cfg.MaxSkew <= 0 {
		cfg.MaxSkew = DefaultMaxSkew
	}
	if cfg.Now == nil {
		cfg.Now = time.Now
	}
	return &Service{cfg: cfg}, nil
}

// Handler returns the HTTP handler exposing `/healthz`,
// `/v1/repo-cache/sync-and-lease`, and `/v1/repo-cache/redeem`.
func (s *Service) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", s.handleHealthz)
	mux.HandleFunc(DefaultSyncAndLeasePath, s.handleSyncAndLease)
	mux.HandleFunc(DefaultRedeemPath, s.handleRedeem)
	return mux
}

func (s *Service) handleHealthz(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":             true,
		"mirror_count":   s.cfg.Mirrors.MirrorCount(),
		"snapshot_count": s.cfg.Snapshots.Len(),
	})
}

func (s *Service) handleSyncAndLease(w http.ResponseWriter, r *http.Request) {
	body, ok := s.authenticateRequest(w, r, s.cfg.IngressSecret)
	if !ok {
		return
	}
	var req SyncAndLeaseRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	if req.InstallationID <= 0 || strings.TrimSpace(req.Owner) == "" || strings.TrimSpace(req.Repo) == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_tenant"})
		return
	}
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}

	syncCtx, cancel := context.WithTimeout(r.Context(), 2*time.Minute)
	defer cancel()
	if err := s.cfg.Mirrors.SyncMirror(syncCtx, SyncMirrorParams{
		InstallationID: req.InstallationID,
		Owner:          req.Owner,
		Repo:           req.Repo,
		CloneURL:       req.CloneURL,
		InstallToken:   req.InstallToken,
		BaseSHA:        req.BaseSHA,
		HeadSHA:        req.HeadSHA,
	}); err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "mirror_sync_failed"})
		return
	}

	now := s.cfg.Now().UTC()
	ttl := DefaultCheckoutLeaseTTL
	if req.TTLSeconds > 0 {
		requested := time.Duration(req.TTLSeconds) * time.Second
		if requested < ttl {
			ttl = requested
		}
	}
	if ttl > MaxCheckoutLeaseTTL {
		ttl = MaxCheckoutLeaseTTL
	}

	token, claims, err := MintLeaseToken(s.cfg.LeaseSecret, CheckoutLeaseClaims{
		JobID:          req.JobID,
		InstallationID: req.InstallationID,
		Owner:          req.Owner,
		Repo:           req.Repo,
		BaseSHA:        req.BaseSHA,
		HeadSHA:        req.HeadSHA,
		IssuedAt:       now.Unix(),
		ExpiresAt:      now.Add(ttl).Unix(),
	}, now)
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "mint_lease_failed"})
		return
	}

	writeJSON(w, http.StatusOK, SyncAndLeaseResponse{
		LeaseToken: token,
		LeaseID:    claims.LeaseID,
		ExpiresAt:  time.Unix(claims.ExpiresAt, 0).UTC().Format(time.RFC3339),
	})
}

func (s *Service) handleRedeem(w http.ResponseWriter, r *http.Request) {
	body, ok := s.authenticateRequest(w, r, s.cfg.WorkerSecret)
	if !ok {
		return
	}
	var req RedeemCheckoutRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	if strings.TrimSpace(req.LeaseToken) == "" {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "missing_lease_token"})
		return
	}

	claims, err := VerifyLeaseToken(s.cfg.LeaseSecret, req.LeaseToken, s.cfg.Now())
	if err != nil {
		if errors.Is(err, ErrExpiredLeaseToken) {
			writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "lease_token_expired"})
			return
		}
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_lease_token"})
		return
	}

	if err := claims.MatchesTarget(req.InstallationID, req.Owner, req.Repo, req.BaseSHA, req.HeadSHA); err != nil {
		writeJSON(w, http.StatusForbidden, map[string]string{"error": "tenant_mismatch"})
		return
	}

	var snapKey *SnapshotKey
	if req.IncludeSnapshot && s.cfg.Snapshots != nil && strings.TrimSpace(req.DevMapVersion) != "" && req.SchemaVersion > 0 {
		k := SnapshotKey{
			InstallationID: claims.InstallationID,
			Owner:          claims.Owner,
			Repo:           claims.Repo,
			BaseSHA:        claims.BaseSHA,
			DevMapVersion:  req.DevMapVersion,
			SchemaVersion:  req.SchemaVersion,
		}
		snapKey = &k
	}

	var archive bytes.Buffer
	exportCtx, cancel := context.WithTimeout(r.Context(), 2*time.Minute)
	defer cancel()
	if err := s.cfg.Mirrors.ExportCheckoutArchive(
		exportCtx,
		&archive,
		claims.InstallationID,
		claims.Owner,
		claims.Repo,
		claims.BaseSHA,
		claims.HeadSHA,
		s.cfg.Snapshots,
		snapKey,
	); err != nil {
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "checkout_unavailable"})
		return
	}

	w.Header().Set("Content-Type", "application/gzip")
	w.Header().Set("X-DevCouncil-Lease-ID", claims.LeaseID)
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(archive.Bytes())
}

func (s *Service) authenticateRequest(w http.ResponseWriter, r *http.Request, secret string) ([]byte, bool) {
	if r.Method != http.MethodPost {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return nil, false
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, maxRequestBodyBytes+1))
	if err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "read_body_failed"})
		return nil, false
	}
	if len(body) > maxRequestBodyBytes {
		writeJSON(w, http.StatusRequestEntityTooLarge, map[string]string{"error": "payload_too_large"})
		return nil, false
	}
	tsHeader := strings.TrimSpace(r.Header.Get(HeaderTimestamp))
	sigHeader := strings.TrimSpace(r.Header.Get(HeaderSignature))
	if !s.verifyTimestamp(tsHeader) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_or_expired_timestamp"})
		return nil, false
	}
	if !VerifyHMACSignature(secret, r.Method, r.URL.Path, tsHeader, body, sigHeader) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_signature"})
		return nil, false
	}
	return body, true
}

func (s *Service) verifyTimestamp(tsHeader string) bool {
	if tsHeader == "" {
		return false
	}
	unixSec, err := strconv.ParseInt(tsHeader, 10, 64)
	if err != nil || unixSec <= 0 {
		return false
	}
	diff := s.cfg.Now().Sub(time.Unix(unixSec, 0))
	if diff < 0 {
		diff = -diff
	}
	return diff <= s.cfg.MaxSkew
}

func writeJSON(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(payload)
}
