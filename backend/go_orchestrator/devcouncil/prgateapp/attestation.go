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
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// AttestationSchemaVersion identifies the signed fixed-vocabulary Manvi
	// verification attestation payload exchanged via gitpulse-relay.
	AttestationSchemaVersion = "devcouncil.verify.attestation/v1"
	// DefaultAttestationUploadPath is the HMAC-authenticated upload endpoint on gitpulse-relay.
	DefaultAttestationUploadPath = "/v1/verify/attestations"
	// DefaultAttestationLookupPath is the HMAC-authenticated lookup endpoint on gitpulse-relay.
	DefaultAttestationLookupPath = "/v1/verify/attestations/lookup"
	// DefaultAttestationMaxSkew bounds acceptable X-DevCouncil-Timestamp skew.
	DefaultAttestationMaxSkew = 5 * time.Minute
	// maxAttestationCriteria bounds per-attestation criterion entries.
	maxAttestationCriteria = 256
)

// VerifyAttestationCriterion carries only a bounded criterion index and a
// fixed-vocabulary lowercase status word — never criterion text or findings.
type VerifyAttestationCriterion struct {
	Index  int    `json:"index"`
	Status string `json:"status"`
}

// VerifyAttestation is the signed, privacy-safe Manvi verification verdict
// published by Waylode to gitpulse-relay and validated by prgateapp.
//
// Privacy invariant: carries only fixed vocabulary, counts, criterion indices,
// and commit SHAs — never source code, command output, diffs, or free text.
type VerifyAttestation struct {
	Schema        string                       `json:"schema"`
	RepositoryID  string                       `json:"repository_id"`
	CommitSHA     string                       `json:"commit_sha"`
	Outcome       string                       `json:"outcome"`
	State         string                       `json:"state"`
	CriteriaMet   int                          `json:"criteria_met"`
	CriteriaTotal int                          `json:"criteria_total"`
	DegradedCount int                          `json:"degraded_count"`
	Criteria      []VerifyAttestationCriterion `json:"criteria,omitempty"`
	IssuedAt      int64                        `json:"issued_at"`
	Signature     string                       `json:"signature"`
}

// AttestationLookupRequest queries gitpulse-relay for a repository/commit attestation.
type AttestationLookupRequest struct {
	RepositoryID string `json:"repository_id"`
	CommitSHA    string `json:"commit_sha"`
}

// AttestationLookupResponse is returned by gitpulse-relay for lookup requests.
type AttestationLookupResponse struct {
	Found       bool               `json:"found"`
	Attestation *VerifyAttestation `json:"attestation,omitempty"`
}

// AttestationClient uploads and looks up signed Manvi verification attestations
// via gitpulse-relay.
type AttestationClient interface {
	LookupAttestation(ctx context.Context, repositoryID, commitSHA string) (*VerifyAttestation, bool, error)
}

// AttestationUploader extends AttestationClient with attestation publication.
type AttestationUploader interface {
	UploadAttestation(ctx context.Context, att VerifyAttestation) error
}

// ComputeAttestationSignature computes the canonical HMAC-SHA256 signature
// binding `(schema, repository_id, commit_sha, outcome, state, criteria_met,
// criteria_total, degraded_count, issued_at)`:
//
//	sha256=<hex(HMAC-SHA256(secret, canonical))>
//
// This exact canonical format is shared byte-for-byte with Waylode's Rust
// `verify_status.rs` publisher and pinned by cross-repo KAT vectors.
func ComputeAttestationSignature(secret string, att VerifyAttestation) string {
	canonical := fmt.Sprintf(
		"%s\n%s\n%s\n%s\n%s\n%d\n%d\n%d\n%d",
		strings.TrimSpace(att.Schema),
		strings.TrimSpace(att.RepositoryID),
		strings.ToLower(strings.TrimSpace(att.CommitSHA)),
		strings.TrimSpace(att.Outcome),
		strings.TrimSpace(att.State),
		att.CriteriaMet,
		att.CriteriaTotal,
		att.DegradedCount,
		att.IssuedAt,
	)
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write([]byte(canonical))
	return "sha256=" + hex.EncodeToString(mac.Sum(nil))
}

// VerifyAttestationSignature validates `att.Signature` in constant time.
// Fails closed when secret or signature is empty.
func VerifyAttestationSignature(secret string, att VerifyAttestation) bool {
	if strings.TrimSpace(secret) == "" || strings.TrimSpace(att.Signature) == "" {
		return false
	}
	expected := ComputeAttestationSignature(secret, att)
	return hmac.Equal([]byte(expected), []byte(strings.TrimSpace(att.Signature)))
}

// ValidateAttestationPrivacy enforces the strict fixed-vocabulary privacy
// boundary on VerifyAttestation before storing or trusting it.
func ValidateAttestationPrivacy(att VerifyAttestation) error {
	if att.Schema != AttestationSchemaVersion {
		return fmt.Errorf("unsupported attestation schema %q", att.Schema)
	}
	repoID := strings.TrimSpace(att.RepositoryID)
	if repoID == "" || len(repoID) > 128 || !isSafeRepoID(repoID) {
		return errors.New("invalid repository_id")
	}
	if !gitrev.IsSHA40(strings.ToLower(strings.TrimSpace(att.CommitSHA))) {
		return errors.New("invalid commit_sha")
	}
	switch att.Outcome {
	case "passed", "failed", "degraded", "error":
	default:
		return fmt.Errorf("invalid attestation outcome %q", att.Outcome)
	}
	if !isFixedVocabWord(att.State) {
		return fmt.Errorf("invalid attestation state %q", att.State)
	}
	if att.CriteriaMet < 0 || att.CriteriaTotal < 0 || att.CriteriaMet > att.CriteriaTotal || att.DegradedCount < 0 {
		return errors.New("invalid attestation counts")
	}
	if len(att.Criteria) > maxAttestationCriteria {
		return errors.New("too many attestation criteria")
	}
	for _, c := range att.Criteria {
		if c.Index < 0 || c.Index > 9999 {
			return errors.New("invalid criterion index")
		}
		if !isFixedVocabWord(c.Status) {
			return fmt.Errorf("invalid criterion status %q", c.Status)
		}
	}
	if att.IssuedAt <= 0 {
		return errors.New("missing issued_at timestamp")
	}
	if !strings.HasPrefix(att.Signature, "sha256=") || len(att.Signature) != len("sha256=")+64 {
		return errors.New("invalid signature format")
	}
	return nil
}

// IsSettledPassed reports whether att is a valid, settled, non-degraded pass
// for the exact repositoryID and commitSHA.
func (a VerifyAttestation) IsSettledPassed(repositoryID, commitSHA string) bool {
	if strings.TrimSpace(a.RepositoryID) != strings.TrimSpace(repositoryID) {
		return false
	}
	if !strings.EqualFold(strings.TrimSpace(a.CommitSHA), strings.TrimSpace(commitSHA)) {
		return false
	}
	return a.Schema == AttestationSchemaVersion &&
		a.State == "settled" &&
		a.Outcome == "passed" &&
		a.DegradedCount == 0
}

func isFixedVocabWord(s string) bool {
	if len(s) == 0 || len(s) > 24 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= 'a' && c <= 'z') || c == '_') {
			return false
		}
	}
	return true
}

func isSafeRepoID(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		ok := (c >= 'a' && c <= 'z') ||
			(c >= 'A' && c <= 'Z') ||
			(c >= '0' && c <= '9') ||
			c == '_' || c == '-' || c == '.' || c == '/'
		if !ok {
			return false
		}
	}
	return true
}

// RelayAttestationClient communicates with gitpulse-relay's HMAC-authenticated
// attestation upload and lookup endpoints over HTTPS (or loopback HTTP in tests).
type RelayAttestationClient struct {
	BaseURL      string
	UploadPath   string // defaults to /v1/verify/attestations
	LookupPath   string // defaults to /v1/verify/attestations/lookup
	ServiceToken string // shared HMAC secret between devcouncil-app and gitpulse-relay
	HTTPClient   *http.Client
	Now          func() time.Time
}

func (c *RelayAttestationClient) resolveEndpoint(override, fallback string) (string, string, error) {
	base := strings.TrimRight(strings.TrimSpace(c.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("relay attestation URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", "", errors.New("relay attestation URL must use https://")
	}
	if strings.TrimSpace(c.ServiceToken) == "" {
		return "", "", errors.New("relay app service secret is not configured")
	}
	p := strings.TrimSpace(override)
	if p == "" {
		p = fallback
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return base + p, p, nil
}

func (c *RelayAttestationClient) doSignedPost(ctx context.Context, endpoint, path string, payload []byte) (*http.Response, error) {
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return nil, err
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
	return client.Do(httpReq)
}

// UploadAttestation uploads a signed VerifyAttestation to gitpulse-relay.
func (c *RelayAttestationClient) UploadAttestation(ctx context.Context, att VerifyAttestation) error {
	if err := ValidateAttestationPrivacy(att); err != nil {
		return fmt.Errorf("invalid attestation: %w", err)
	}
	endpoint, path, err := c.resolveEndpoint(c.UploadPath, DefaultAttestationUploadPath)
	if err != nil {
		return err
	}
	payload, err := json.Marshal(att)
	if err != nil {
		return err
	}
	resp, err := c.doSignedPost(ctx, endpoint, path, payload)
	if err != nil {
		return fmt.Errorf("relay attestation upload: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.ReadAll(io.LimitReader(resp.Body, 64*1024))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("relay attestation upload returned HTTP %d", resp.StatusCode)
	}
	return nil
}

// LookupAttestation queries gitpulse-relay for the signed attestation bound to
// (repositoryID, commitSHA) and verifies both its privacy constraints and its
// HMAC-SHA256 signature before returning it.
func (c *RelayAttestationClient) LookupAttestation(ctx context.Context, repositoryID, commitSHA string) (*VerifyAttestation, bool, error) {
	endpoint, path, err := c.resolveEndpoint(c.LookupPath, DefaultAttestationLookupPath)
	if err != nil {
		return nil, false, err
	}
	payload, err := json.Marshal(AttestationLookupRequest{
		RepositoryID: strings.TrimSpace(repositoryID),
		CommitSHA:    strings.ToLower(strings.TrimSpace(commitSHA)),
	})
	if err != nil {
		return nil, false, err
	}
	resp, err := c.doSignedPost(ctx, endpoint, path, payload)
	if err != nil {
		return nil, false, fmt.Errorf("relay attestation lookup: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return nil, false, fmt.Errorf("read relay attestation response: %w", err)
	}
	if resp.StatusCode == http.StatusNotFound {
		return nil, false, nil
	}
	if resp.StatusCode != http.StatusOK {
		return nil, false, fmt.Errorf("relay attestation lookup returned HTTP %d", resp.StatusCode)
	}
	var parsed AttestationLookupResponse
	if err := json.Unmarshal(body, &parsed); err != nil {
		return nil, false, fmt.Errorf("decode relay attestation response: %w", err)
	}
	if !parsed.Found || parsed.Attestation == nil {
		return nil, false, nil
	}
	if err := ValidateAttestationPrivacy(*parsed.Attestation); err != nil {
		return nil, false, fmt.Errorf("relay returned invalid attestation: %w", err)
	}
	if !VerifyAttestationSignature(strings.TrimSpace(c.ServiceToken), *parsed.Attestation) {
		return nil, false, errors.New("attestation signature verification failed")
	}
	return parsed.Attestation, true, nil
}

// AttestationRelayHandler implements the gitpulse-relay signed attestation
// upload (`POST /v1/verify/attestations`) and lookup (`POST /v1/verify/attestations/lookup`)
// HTTP endpoints using the shared HMAC-SHA256 service-auth contract.
type AttestationRelayHandler struct {
	ServiceToken string
	MaxSkew      time.Duration
	Now          func() time.Time

	mu      sync.RWMutex
	records map[string]VerifyAttestation
}

// NewAttestationRelayHandler constructs a concurrency-safe attestation relay handler.
func NewAttestationRelayHandler(serviceToken string) *AttestationRelayHandler {
	return &AttestationRelayHandler{
		ServiceToken: strings.TrimSpace(serviceToken),
		MaxSkew:      DefaultAttestationMaxSkew,
		Now:          time.Now,
		records:      make(map[string]VerifyAttestation),
	}
}

func attestationKey(repoID, commitSHA string) string {
	return strings.TrimSpace(repoID) + ":" + strings.ToLower(strings.TrimSpace(commitSHA))
}

// ServeHTTP handles HMAC-authenticated attestation upload and lookup requests.
func (h *AttestationRelayHandler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	if strings.TrimSpace(h.ServiceToken) == "" {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "service_token_unconfigured"})
		return
	}

	body, err := io.ReadAll(io.LimitReader(r.Body, 256*1024+1))
	if err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "read_body_failed"})
		return
	}
	if len(body) > 256*1024 {
		writeJSON(w, http.StatusRequestEntityTooLarge, map[string]string{"error": "payload_too_large"})
		return
	}

	ts := strings.TrimSpace(r.Header.Get(HeaderAppTimestamp))
	sig := strings.TrimSpace(r.Header.Get(HeaderAppSignature))
	if !h.validTimestamp(ts) || !VerifyAppServiceSignature(h.ServiceToken, r.Method, r.URL.Path, ts, body, sig) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_signature"})
		return
	}

	switch r.URL.Path {
	case DefaultAttestationUploadPath:
		h.handleUpload(w, body)
	case DefaultAttestationLookupPath:
		h.handleLookup(w, body)
	default:
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "not_found"})
	}
}

func (h *AttestationRelayHandler) validTimestamp(ts string) bool {
	unixSec, err := strconv.ParseInt(ts, 10, 64)
	if err != nil || unixSec <= 0 {
		return false
	}
	nowFn := h.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	skew := h.MaxSkew
	if skew <= 0 {
		skew = DefaultAttestationMaxSkew
	}
	delta := nowFn().Sub(time.Unix(unixSec, 0))
	if delta < 0 {
		delta = -delta
	}
	return delta <= skew
}

func (h *AttestationRelayHandler) handleUpload(w http.ResponseWriter, body []byte) {
	var att VerifyAttestation
	if err := json.Unmarshal(body, &att); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	if err := ValidateAttestationPrivacy(att); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_attestation", "message": err.Error()})
		return
	}
	if !VerifyAttestationSignature(h.ServiceToken, att) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_attestation_signature"})
		return
	}
	att.CommitSHA = strings.ToLower(strings.TrimSpace(att.CommitSHA))
	att.RepositoryID = strings.TrimSpace(att.RepositoryID)

	h.mu.Lock()
	if h.records == nil {
		h.records = make(map[string]VerifyAttestation)
	}
	h.records[attestationKey(att.RepositoryID, att.CommitSHA)] = att
	h.mu.Unlock()

	writeJSON(w, http.StatusOK, map[string]any{
		"ok":            true,
		"repository_id": att.RepositoryID,
		"commit_sha":    att.CommitSHA,
		"outcome":       att.Outcome,
	})
}

func (h *AttestationRelayHandler) handleLookup(w http.ResponseWriter, body []byte) {
	var req AttestationLookupRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	repoID := strings.TrimSpace(req.RepositoryID)
	commitSHA := strings.ToLower(strings.TrimSpace(req.CommitSHA))
	if repoID == "" || !gitrev.IsSHA40(commitSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_lookup_request"})
		return
	}

	h.mu.RLock()
	att, ok := h.records[attestationKey(repoID, commitSHA)]
	h.mu.RUnlock()

	if !ok {
		writeJSON(w, http.StatusOK, AttestationLookupResponse{Found: false})
		return
	}
	attCopy := att
	writeJSON(w, http.StatusOK, AttestationLookupResponse{
		Found:       true,
		Attestation: &attCopy,
	})
}
