package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// ReviewDispatchSchema identifies the versioned wire payload dispatched from
	// `devcouncil-app` to `gitpulse-relay` for dedicated Manvi `work.review.pr` workers.
	ReviewDispatchSchema = "devcouncil.pr_gate.review_dispatch/v1"

	// DefaultReviewDispatchPath is the HMAC-authenticated relay queue endpoint
	// for metered Manvi PR review dispatch.
	DefaultReviewDispatchPath = "/v1/pr-gate/review-dispatch"

	// DefaultReviewSliceBudget is the default DevMap token budget passed to
	// CLIRunner.RunReviewSlice when building an InternalReviewSlice.
	DefaultReviewSliceBudget = 8000

	maxReviewDispatchSnippetBytes = 16 << 10
)

// ReviewDispatchDevMapSlice is the wire-compatible DevMap call-graph slice
// entry forwarded to Manvi workers (matching Manvi's `serve.PRDevMapSlice`).
type ReviewDispatchDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// ReviewDispatchRequest is the HMAC-signed, dcredact-scrubbed payload posted
// from `devcouncil-app` to `gitpulse-relay` to enqueue a metered
// `work.review.pr` job for a dedicated Manvi worker.
//
// Credential isolation invariant: ReviewDispatchRequest NEVER carries GitHub
// installation tokens or LLM provider credentials.
type ReviewDispatchRequest struct {
	Schema                 string                      `json:"schema"`
	JobID                  string                      `json:"job_id"`
	InstallationID         int64                       `json:"installation_id"`
	CheckRunID             int64                       `json:"check_run_id"`
	Owner                  string                      `json:"owner"`
	Repo                   string                      `json:"repo"`
	PullNumber             int                         `json:"pull_number"`
	BaseSHA                string                      `json:"base_sha"`
	HeadSHA                string                      `json:"head_sha"`
	LastReviewedSHA        string                      `json:"last_reviewed_sha,omitempty"`
	HeadRef                string                      `json:"head_ref,omitempty"`
	IsCrossRepository      bool                        `json:"is_cross_repository"`
	Title                  string                      `json:"title,omitempty"`
	Description            string                      `json:"description,omitempty"`
	DevMapSlices           []ReviewDispatchDevMapSlice `json:"devmap_slices,omitempty"`
	CheckoutLeaseToken     string                      `json:"checkout_lease_token,omitempty"`
	CheckoutLeaseExpiresAt string                      `json:"checkout_lease_expires_at,omitempty"`
	BudgetEnvelope         BudgetEnvelope              `json:"budget_envelope"`
	EgressConsent          EgressConsent               `json:"egress_consent"`
	CallbackURL            string                      `json:"callback_url,omitempty"`
	DispatchedAt           string                      `json:"dispatched_at"`
}

// ReviewDispatcher enqueues metered `work.review.pr` jobs onto `gitpulse-relay`.
type ReviewDispatcher interface {
	DispatchReview(ctx context.Context, req ReviewDispatchRequest) error
}

// ValidateReviewDispatchRequest enforces fail-closed invariants before any
// review job leaves `devcouncil-app`.
func ValidateReviewDispatchRequest(req ReviewDispatchRequest) error {
	if strings.TrimSpace(req.Owner) == "" || strings.TrimSpace(req.Repo) == "" {
		return errors.New("review dispatch requires owner and repo")
	}
	if req.PullNumber <= 0 {
		return errors.New("review dispatch requires positive pull_number")
	}
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return errors.New("review dispatch requires 40-hex base_sha and head_sha")
	}
	if req.BudgetEnvelope.MaxSpendNanoUSD <= 0 || strings.TrimSpace(req.BudgetEnvelope.EnvelopeToken) == "" {
		return errors.New("review dispatch requires positive budget_envelope.max_spend_nano_usd and envelope_token")
	}
	if !req.EgressConsent.Approved || !IsValidEgressProvider(req.EgressConsent.Provider) {
		return errors.New("review dispatch requires approved egress_consent with exact provider class (aws_bedrock or anthropic_api)")
	}
	return nil
}

// BuildReviewDispatchSlices maps a private InternalReviewSlice (produced by
// CLIRunner.RunReviewSlice) into wire-compatible ReviewDispatchDevMapSlice
// entries without ever populating public prgate.Report fields.
func BuildReviewDispatchSlices(slice InternalReviewSlice) []ReviewDispatchDevMapSlice {
	if slice.Slice == nil {
		return nil
	}
	byPath := make(map[string]*ReviewDispatchDevMapSlice)
	ensure := func(path string) *ReviewDispatchDevMapSlice {
		p := strings.TrimSpace(path)
		if p == "" {
			return nil
		}
		if entry, ok := byPath[p]; ok {
			return entry
		}
		entry := &ReviewDispatchDevMapSlice{Path: p}
		byPath[p] = entry
		return entry
	}
	appendSnippet := func(entry *ReviewDispatchDevMapSlice, block string) {
		block = strings.TrimSpace(block)
		if entry == nil || block == "" {
			return
		}
		if len(entry.Snippet) >= maxReviewDispatchSnippetBytes {
			return
		}
		sep := ""
		if entry.Snippet != "" {
			sep = "\n\n"
		}
		remaining := maxReviewDispatchSnippetBytes - len(entry.Snippet) - len(sep)
		if remaining <= 0 {
			return
		}
		if len(block) > remaining {
			block = block[:remaining]
		}
		entry.Snippet += sep + block
	}

	for _, sym := range slice.Slice.Symbols {
		entry := ensure(sym.FilePath)
		if entry == nil {
			continue
		}
		if name := strings.TrimSpace(sym.QualifiedName); name != "" {
			entry.ImpactedSymbols = append(entry.ImpactedSymbols, name)
		}
		appendSnippet(entry, sym.Body)
	}
	for _, hunk := range slice.Slice.Hunks {
		entry := ensure(hunk.FilePath)
		if entry == nil {
			continue
		}
		appendSnippet(entry, hunk.Patch)
	}
	for _, caller := range slice.Slice.Callers {
		entry := ensure(caller.FilePath)
		if entry == nil {
			continue
		}
		label := strings.TrimSpace(caller.QualifiedName)
		if label == "" {
			label = caller.FilePath
		}
		entry.Callers = append(entry.Callers, label)
	}

	if len(byPath) == 0 {
		return nil
	}
	paths := make([]string, 0, len(byPath))
	for p := range byPath {
		paths = append(paths, p)
	}
	sort.Strings(paths)

	out := make([]ReviewDispatchDevMapSlice, 0, len(paths))
	for _, p := range paths {
		entry := byPath[p]
		entry.ImpactedSymbols = dedupAndSortStrings(entry.ImpactedSymbols)
		entry.Callers = dedupAndSortStrings(entry.Callers)
		entry.AffectedTests = dedupAndSortStrings(entry.AffectedTests)
		out = append(out, *entry)
	}
	return out
}

// sliceIsReadable reports whether DevMap could read the change at all. If one of
// the commits is not there, as after a force-push, it answers without an error.
func sliceIsReadable(slice InternalReviewSlice) bool {
	return slice.Slice != nil && slice.Slice.Resolution != "unavailable" &&
		!slices.ContainsFunc(slice.Slice.Unavailable, func(u devmap.BlastUnavailable) bool { return u.Kind == "change_unreadable" })
}

// sliceChangedFiles lists the changed files that a slice names. The budget can
// leave some out.
func sliceChangedFiles(slice InternalReviewSlice) []string {
	if slice.Slice == nil {
		return nil
	}
	var paths []string
	for _, hunk := range slice.Slice.Hunks {
		paths = append(paths, hunk.FilePath)
	}
	for _, sym := range slice.Slice.Symbols {
		paths = append(paths, sym.FilePath)
	}
	for _, u := range slice.Slice.Unattributed {
		paths = append(paths, u.Path)
	}
	return dedupAndSortStrings(paths)
}

// ScrubbingReviewDispatcher wraps a ReviewDispatcher at the relay egress
// boundary so every ReviewDispatchRequest is validated fail-closed and scrubbed
// via redact.ScrubStructured before delegation.
type ScrubbingReviewDispatcher struct {
	Inner    ReviewDispatcher
	Scrubber *redact.Scrubber
}

// DispatchReview validates and scrubs req fail-closed before delegating to Inner.
func (d *ScrubbingReviewDispatcher) DispatchReview(ctx context.Context, req ReviewDispatchRequest) error {
	if d == nil || d.Inner == nil {
		return errors.New("review dispatcher is nil")
	}
	if err := ValidateReviewDispatchRequest(req); err != nil {
		return err
	}
	origLeaseToken := req.CheckoutLeaseToken
	if err := d.Scrubber.ScrubStructured(ctx, &req, redact.StructuredOptions{}); err != nil {
		return fmt.Errorf("scrub review dispatch request: %w", err)
	}
	if origLeaseToken != "" && req.CheckoutLeaseToken != origLeaseToken {
		return errors.New("post-scrub review dispatch validation failed: checkout_lease_token was modified by redaction")
	}
	// Re-validate after scrubbing so a redacted envelope token or provider
	// class fails closed instead of dispatching a corrupted request.
	if err := ValidateReviewDispatchRequest(req); err != nil {
		return fmt.Errorf("post-scrub review dispatch validation failed: %w", err)
	}
	return d.Inner.DispatchReview(ctx, req)
}

// HTTPRelayReviewDispatcher posts HMAC-SHA256 authenticated, dcredact-scrubbed
// ReviewDispatchRequest payloads to `gitpulse-relay` over HTTPS (or loopback
// HTTP in tests).
type HTTPRelayReviewDispatcher struct {
	BaseURL      string
	EndpointPath string
	ServiceToken string
	HTTPClient   *http.Client
	Now          func() time.Time
	Scrubber     *redact.Scrubber
}

func (d *HTTPRelayReviewDispatcher) endpoint() (string, string, error) {
	base := strings.TrimRight(strings.TrimSpace(d.BaseURL), "/")
	if base == "" {
		return "", "", errors.New("relay review dispatch URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", "", errors.New("relay review dispatch URL must use https://")
	}
	if strings.TrimSpace(d.ServiceToken) == "" {
		return "", "", errors.New("relay review dispatch service token is not configured")
	}
	p := strings.TrimSpace(d.EndpointPath)
	if p == "" {
		p = DefaultReviewDispatchPath
	}
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	return base + p, p, nil
}

// DispatchReview validates, scrubs fail-closed, signs with HMAC-SHA256, and
// POSTs the ReviewDispatchRequest to `gitpulse-relay`.
func (d *HTTPRelayReviewDispatcher) DispatchReview(ctx context.Context, req ReviewDispatchRequest) error {
	endpoint, path, err := d.endpoint()
	if err != nil {
		return err
	}
	if req.Schema == "" {
		req.Schema = ReviewDispatchSchema
	}
	if err := ValidateReviewDispatchRequest(req); err != nil {
		return err
	}
	if err := d.Scrubber.ScrubStructured(ctx, &req, redact.StructuredOptions{}); err != nil {
		return fmt.Errorf("scrub review dispatch request: %w", err)
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return fmt.Errorf("marshal review dispatch request: %w", err)
	}

	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	nowFn := d.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(d.ServiceToken), http.MethodPost, path, ts, payload)
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set("User-Agent", "devcouncil-pr-gate-app")
	httpReq.Header.Set(HeaderAppTimestamp, ts)
	httpReq.Header.Set(HeaderAppSignature, sig)

	client := d.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 15 * time.Second}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return fmt.Errorf("relay review dispatch request: %w", err)
	}
	defer resp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 64*1024))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("relay review dispatch failed (HTTP %d)", resp.StatusCode)
	}
	return nil
}
