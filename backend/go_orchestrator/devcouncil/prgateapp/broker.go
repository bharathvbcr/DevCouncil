package prgateapp

import (
	"bytes"
	"context"
	"crypto/tls"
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
	// DefaultBrokerSessionPath is the relay/broker session minting endpoint.
	DefaultBrokerSessionPath = "/v1/broker/session"
	// DefaultBrokerMessagesPath is the metered inference endpoint on waylode-bedrock-proxy.
	DefaultBrokerMessagesPath = "/v1/messages"
	// HeaderBrokerSessionToken carries the short-lived broker session token.
	HeaderBrokerSessionToken = "X-Waylode-Labs-Token"
	// HeaderMeteredComputeConsent carries the active disclosure version proving
	// explicit user opt-in before minting any broker session token.
	HeaderMeteredComputeConsent = "X-Waylode-Metered-Compute-Consent"
	// HeaderBrokerAttemptID carries an idempotent attempt identifier per turn.
	HeaderBrokerAttemptID = "X-Waylode-Attempt-Id"
)

// RejectionUnbilled reports whether an HTTP status from waylode-bedrock-proxy
// proves the turn was refused before billable inference began, matching
// Manvi/manvi/llm/labs/adapter.go:L214-L220.
func RejectionUnbilled(status int) bool {
	switch status {
	case 400, 401, 402, 403, 404, 413, 429, 503:
		return true
	}
	return false
}

// CreditExhaustedError reports HTTP 402 from the metered token broker (hard
// Bedrock credit cap reached). Never retried.
type CreditExhaustedError struct {
	Message string
}

func (e *CreditExhaustedError) Error() string {
	if e.Message != "" {
		return "bedrock-broker: credit exhausted (http 402): " + e.Message
	}
	return "bedrock-broker: credit exhausted (http 402): metered Bedrock credit cap reached"
}

// Retryable is always false so an exhausted cap halts immediately.
func (*CreditExhaustedError) Retryable() bool { return false }

// LedgerUnavailableError reports HTTP 503 fail-closed when the central
// gitpulse-relay credit ledger is unreachable. Never retried.
type LedgerUnavailableError struct {
	Message string
}

func (e *LedgerUnavailableError) Error() string {
	if e.Message != "" {
		return "bedrock-broker: central credit ledger unavailable (http 503): " + e.Message
	}
	return "bedrock-broker: central credit ledger unavailable (http 503): failing closed"
}

// Retryable is always false so fail-closed refusals do not spin.
func (*LedgerUnavailableError) Retryable() bool { return false }

// ConsentRequiredError reports HTTP 403 metered_compute_consent_required when
// active metered compute consent has not been granted.
type ConsentRequiredError struct {
	Message string
}

func (e *ConsentRequiredError) Error() string {
	if e.Message != "" {
		return "bedrock-broker: metered compute consent required: " + e.Message
	}
	return "bedrock-broker: metered compute consent required"
}

// Retryable is always false.
func (*ConsentRequiredError) Retryable() bool { return false }

// PreFlightBudgetError reports that the pre-flight DevMap cost estimate
// exceeded remaining account credits before invoking Bedrock.
type PreFlightBudgetError struct {
	EstimatedNanoUSD int64
	RemainingNanoUSD int64
}

func (e *PreFlightBudgetError) Error() string {
	return fmt.Sprintf("bedrock-broker: pre-flight estimate (%d nano-USD) exceeds remaining credits (%d nano-USD)",
		e.EstimatedNanoUSD, e.RemainingNanoUSD)
}

// Retryable is always false.
func (*PreFlightBudgetError) Retryable() bool { return false }

// BrokerSessionRequest requests a short-lived broker session token.
type BrokerSessionRequest struct {
	AccountID      string `json:"account_id"`
	RepositoryID   string `json:"repository_id,omitempty"`
	ServiceTier    string `json:"service_tier,omitempty"`
	MaxSpendNano   int64  `json:"max_spend_nano,omitempty"`
	ConsentVersion string `json:"-"`
}

// BrokerSession holds a minted short-lived session token and remaining balance.
type BrokerSession struct {
	SessionID        string `json:"session_id"`
	SessionToken     string `json:"session_token"`
	ExpiresAtUnix    int64  `json:"expires_at_unix"`
	RemainingNanoUSD int64  `json:"remaining_nano_usd"`
	CapNanoUSD       int64  `json:"cap_nano_usd"`
	ConsentVersion   string `json:"consent_version"`
}

// BrokerTurnRequest sends one metered inference turn to waylode-bedrock-proxy.
type BrokerTurnRequest struct {
	AttemptID   string `json:"-"`
	Model       string `json:"model"`
	MaxTokens   int    `json:"max_tokens"`
	ServiceTier string `json:"service_tier,omitempty"`
	Stream      bool   `json:"stream"`
	System      string `json:"system,omitempty"`
	Messages    []any  `json:"messages"`
}

// BrokerTurnResponse captures the non-sensitive outcome of a completed turn.
type BrokerTurnResponse struct {
	AttemptID    string
	Summary      string
	InputTokens  int
	OutputTokens int
	ServiceTier  string
}

// BrokerClient communicates with the network waylode-bedrock-proxy token broker.
type BrokerClient interface {
	MintSession(ctx context.Context, req BrokerSessionRequest) (BrokerSession, error)
	InvokeTurn(ctx context.Context, sessionToken string, req BrokerTurnRequest) (BrokerTurnResponse, error)
}

// HTTPBrokerClient authenticates hosted prgateapp workers to the network
// waylode-bedrock-proxy using HMAC-SHA256 and/or mTLS credentials.
type HTTPBrokerClient struct {
	BaseURL      string
	SessionPath  string
	MessagesPath string
	ServiceToken string      // shared HMAC-SHA256 secret
	TLSConfig    *tls.Config // optional mTLS client certificate config
	HTTPClient   *http.Client
	Now          func() time.Time
}

func (c *HTTPBrokerClient) client() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	tr := http.DefaultTransport.(*http.Transport).Clone()
	if c.TLSConfig != nil {
		tr.TLSClientConfig = c.TLSConfig.Clone()
	}
	return &http.Client{
		Timeout:   90 * time.Second,
		Transport: tr,
	}
}

func (c *HTTPBrokerClient) baseURL() (string, error) {
	base := strings.TrimRight(strings.TrimSpace(c.BaseURL), "/")
	if base == "" {
		return "", errors.New("bedrock broker URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return "", errors.New("bedrock broker URL must use https://")
	}
	if strings.TrimSpace(c.ServiceToken) == "" && c.TLSConfig == nil {
		return "", errors.New("bedrock broker requires HMAC service secret or mTLS credentials")
	}
	return base, nil
}

func (c *HTTPBrokerClient) signHeaders(req *http.Request, path string, body []byte) {
	if strings.TrimSpace(c.ServiceToken) == "" {
		return
	}
	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(strings.TrimSpace(c.ServiceToken), req.Method, path, ts, body)
	req.Header.Set(HeaderAppTimestamp, ts)
	req.Header.Set(HeaderAppSignature, sig)
}

type brokerErrorEnvelope struct {
	Type  string `json:"type"`
	Error *struct {
		Type    string `json:"type"`
		Message string `json:"message"`
	} `json:"error"`
}

func classifyBrokerHTTPError(status int, body []byte) error {
	var env brokerErrorEnvelope
	_ = json.Unmarshal(body, &env)
	errType := ""
	msg := ""
	if env.Error != nil {
		errType = strings.TrimSpace(env.Error.Type)
		msg = strings.TrimSpace(env.Error.Message)
	}
	switch status {
	case http.StatusPaymentRequired:
		return &CreditExhaustedError{Message: msg}
	case http.StatusServiceUnavailable:
		return &LedgerUnavailableError{Message: msg}
	case http.StatusForbidden:
		if errType == "metered_compute_consent_required" {
			return &ConsentRequiredError{Message: msg}
		}
	}
	if msg == "" {
		msg = fmt.Sprintf("HTTP %d", status)
	}
	return fmt.Errorf("bedrock-broker: request rejected (%d): %s", status, msg)
}

// MintSession requests a short-lived broker session token after presenting
// active metered compute consent. Zero retries on 402/403/503.
func (c *HTTPBrokerClient) MintSession(ctx context.Context, req BrokerSessionRequest) (BrokerSession, error) {
	base, err := c.baseURL()
	if err != nil {
		return BrokerSession{}, err
	}
	consent := strings.TrimSpace(req.ConsentVersion)
	if consent == "" {
		return BrokerSession{}, &ConsentRequiredError{Message: "missing X-Waylode-Metered-Compute-Consent header"}
	}
	path := strings.TrimSpace(c.SessionPath)
	if path == "" {
		path = DefaultBrokerSessionPath
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return BrokerSession{}, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, base+path, bytes.NewReader(payload))
	if err != nil {
		return BrokerSession{}, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set(HeaderMeteredComputeConsent, consent)
	c.signHeaders(httpReq, path, payload)

	resp, err := c.client().Do(httpReq)
	if err != nil {
		return BrokerSession{}, &LedgerUnavailableError{Message: "broker unreachable"}
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 256*1024))
	if err != nil {
		return BrokerSession{}, &LedgerUnavailableError{Message: "failed reading broker session response"}
	}
	if resp.StatusCode != http.StatusOK {
		return BrokerSession{}, classifyBrokerHTTPError(resp.StatusCode, body)
	}
	var out BrokerSession
	if err := json.Unmarshal(body, &out); err != nil {
		return BrokerSession{}, fmt.Errorf("bedrock-broker: decode session response: %w", err)
	}
	if strings.TrimSpace(out.SessionToken) == "" {
		return BrokerSession{}, errors.New("bedrock-broker: empty session token returned")
	}
	return out, nil
}

// InvokeTurn executes a single metered inference turn through the token broker
// with zero retries on HTTP 402 or HTTP 503.
func (c *HTTPBrokerClient) InvokeTurn(ctx context.Context, sessionToken string, req BrokerTurnRequest) (BrokerTurnResponse, error) {
	base, err := c.baseURL()
	if err != nil {
		return BrokerTurnResponse{}, err
	}
	if strings.TrimSpace(sessionToken) == "" {
		return BrokerTurnResponse{}, errors.New("bedrock-broker: session token is empty")
	}
	path := strings.TrimSpace(c.MessagesPath)
	if path == "" {
		path = DefaultBrokerMessagesPath
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return BrokerTurnResponse{}, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, base+path, bytes.NewReader(payload))
	if err != nil {
		return BrokerTurnResponse{}, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set(HeaderBrokerSessionToken, strings.TrimSpace(sessionToken))
	if strings.TrimSpace(req.AttemptID) != "" {
		httpReq.Header.Set(HeaderBrokerAttemptID, strings.TrimSpace(req.AttemptID))
	}
	c.signHeaders(httpReq, path, payload)

	resp, err := c.client().Do(httpReq)
	if err != nil {
		return BrokerTurnResponse{}, &LedgerUnavailableError{Message: "broker unreachable"}
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 4*1024*1024))
	if err != nil {
		return BrokerTurnResponse{}, fmt.Errorf("bedrock-broker: read turn response: %w", err)
	}
	if resp.StatusCode != http.StatusOK {
		return BrokerTurnResponse{}, classifyBrokerHTTPError(resp.StatusCode, body)
	}

	var parsed struct {
		ServiceTier string `json:"service_tier"`
		Content     []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"content"`
		Usage struct {
			InputTokens  int `json:"input_tokens"`
			OutputTokens int `json:"output_tokens"`
		} `json:"usage"`
	}
	_ = json.Unmarshal(body, &parsed)

	var summary strings.Builder
	for _, blk := range parsed.Content {
		if blk.Type == "text" && blk.Text != "" {
			if summary.Len() > 0 {
				summary.WriteByte('\n')
			}
			summary.WriteString(blk.Text)
		}
	}
	return BrokerTurnResponse{
		AttemptID:    resp.Header.Get(HeaderBrokerAttemptID),
		Summary:      strings.TrimSpace(summary.String()),
		InputTokens:  parsed.Usage.InputTokens,
		OutputTokens: parsed.Usage.OutputTokens,
		ServiceTier:  parsed.ServiceTier,
	}, nil
}

// AgenticReviewRequest carries non-sensitive PR context into Stage 2 metered review.
type AgenticReviewRequest struct {
	Owner            string
	Repo             string
	RepositoryID     string
	AccountID        string
	HeadSHA          string
	PullNumber       int
	Report           prgate.Report
	ExtraPromptBytes int
	PromptContent    string // Never logged, written to disk, or included in Check Run summaries.
}

// AgenticReviewResult is the privacy-safe outcome of Stage 2 metered review.
type AgenticReviewResult struct {
	Completed        bool
	TurnsExecuted    int
	EstimatedNanoUSD int64
	Notice           string
}

// AgenticReviewer executes Stage 2 metered agentic PR review independently of
// Stage 1 deterministic `devcouncil pr-gate`.
type AgenticReviewer interface {
	Review(ctx context.Context, req AgenticReviewRequest) (AgenticReviewResult, error)
}

// MeteredAgenticReviewer runs pre-flight DevMap cost estimation, requests a
// consent-gated short-lived broker session, and executes bounded metered turns
// through BrokerClient.
type MeteredAgenticReviewer struct {
	Broker         BrokerClient
	ConsentVersion string
	Model          string
	ServiceTier    string
	MaxOutput      int
	MaxTurns       int
}

// Review performs pre-flight estimation, session minting, and metered turns.
// On HTTP 402 (CreditExhaustedError) or HTTP 503 (LedgerUnavailableError), it
// halts immediately on the first refusal with zero retries.
func (r *MeteredAgenticReviewer) Review(ctx context.Context, req AgenticReviewRequest) (AgenticReviewResult, error) {
	if r == nil || r.Broker == nil {
		return AgenticReviewResult{}, nil
	}
	model := strings.TrimSpace(r.Model)
	if model == "" {
		model = DefaultAgenticModel
	}
	tier := strings.ToLower(strings.TrimSpace(r.ServiceTier))
	if tier == "" {
		tier = ServiceTierFlex
	}
	maxOut := r.MaxOutput
	if maxOut <= 0 {
		maxOut = DefaultAgenticMaxOutputTokens
	}
	maxTurns := r.MaxTurns
	if maxTurns <= 0 {
		maxTurns = 1
	}

	extraBytes := req.ExtraPromptBytes
	if len(req.PromptContent) > extraBytes {
		extraBytes = len(req.PromptContent)
	}

	// Step 1: Pre-flight DevMap cost estimation BEFORE requesting a broker session.
	est, err := EstimatePromptCost(req.Report, PreFlightOptions{
		Model:            model,
		ServiceTier:      tier,
		MaxOutputTokens:  maxOut,
		ExtraPromptBytes: extraBytes,
		MaxTurns:         maxTurns,
	})
	if err != nil {
		return AgenticReviewResult{}, err
	}

	// Step 2: Request a short-lived broker session (requires active metered consent).
	session, err := r.Broker.MintSession(ctx, BrokerSessionRequest{
		AccountID:      req.AccountID,
		RepositoryID:   req.RepositoryID,
		ServiceTier:    tier,
		MaxSpendNano:   est.TotalEstimatedNanoUSD,
		ConsentVersion: r.ConsentVersion,
	})
	if err != nil {
		return AgenticReviewResult{EstimatedNanoUSD: est.TotalEstimatedNanoUSD}, err
	}

	// Step 3: Reject oversized prompts pre-flight before Bedrock invocation.
	if est.TotalEstimatedNanoUSD > session.RemainingNanoUSD {
		return AgenticReviewResult{EstimatedNanoUSD: est.TotalEstimatedNanoUSD}, &PreFlightBudgetError{
			EstimatedNanoUSD: est.TotalEstimatedNanoUSD,
			RemainingNanoUSD: session.RemainingNanoUSD,
		}
	}

	// Step 4: Execute metered turns through the broker; halt immediately on first refusal.
	turnsDone := 0
	for turn := 1; turn <= maxTurns; turn++ {
		promptText := req.PromptContent
		if promptText == "" {
			promptText = fmt.Sprintf("DevMap blast summary: changed_files=%d seeds=%d impacted=%d findings=%d",
				req.Report.Summary.ChangedFiles, req.Report.Blast.SeedsCount, req.Report.Blast.ImpactedCount, len(req.Report.Findings))
		}
		_, turnErr := r.Broker.InvokeTurn(ctx, session.SessionToken, BrokerTurnRequest{
			AttemptID:   fmt.Sprintf("%s-pr%d-t%d", req.HeadSHA, req.PullNumber, turn),
			Model:       model,
			MaxTokens:   maxOut,
			ServiceTier: tier,
			Stream:      false,
			System:      "You are a read-only DevCouncil PR reviewer. Provide concise, privacy-safe review findings.",
			Messages: []any{
				map[string]any{
					"role": "user",
					"content": []map[string]string{
						{"type": "text", "text": promptText},
					},
				},
			},
		})
		if turnErr != nil {
			// Halt immediately with zero retries on 402/503 or any broker refusal.
			return AgenticReviewResult{
				Completed:        false,
				TurnsExecuted:    turnsDone,
				EstimatedNanoUSD: est.TotalEstimatedNanoUSD,
			}, turnErr
		}
		turnsDone++
	}

	return AgenticReviewResult{
		Completed:        true,
		TurnsExecuted:    turnsDone,
		EstimatedNanoUSD: est.TotalEstimatedNanoUSD,
		Notice:           fmt.Sprintf("Metered agentic review completed (%d turn(s), tier: `%s`).", turnsDone, sanitizeCode(tier)),
	}, nil
}

// formatMeteredReviewNotice maps Stage 2 outcomes/errors into a privacy-safe
// Check Run notice that never leaks prompt contents or broker session tokens.
func formatMeteredReviewNotice(res AgenticReviewResult, err error) string {
	if err == nil {
		if strings.TrimSpace(res.Notice) == "" {
			return ""
		}
		return "\n\n---\n**Metered Agentic Review:** " + sanitizeAnnotationText(res.Notice)
	}
	var exhausted *CreditExhaustedError
	if errors.As(err, &exhausted) {
		return "\n\n---\n**Metered Agentic Review (Skipped — Credit Cap Reached):** Metered Bedrock credits are exhausted (HTTP 402). Deterministic static gates completed unaffected."
	}
	var preflight *PreFlightBudgetError
	if errors.As(err, &preflight) {
		return "\n\n---\n**Metered Agentic Review (Skipped — Pre-Flight Credit Cap):** Estimated review cost exceeds remaining metered Bedrock credits. Deterministic static gates completed unaffected."
	}
	var unavail *LedgerUnavailableError
	if errors.As(err, &unavail) {
		return "\n\n---\n**Metered Agentic Review (Skipped — Service Unavailable):** Central credit ledger is temporarily unavailable (HTTP 503; failing closed). Deterministic static gates completed unaffected."
	}
	var consent *ConsentRequiredError
	if errors.As(err, &consent) {
		return "\n\n---\n**Metered Agentic Review (Skipped — Consent Required):** Active metered compute consent is required before running hosted agentic inference. Deterministic static gates completed unaffected."
	}
	return "\n\n---\n**Metered Agentic Review (Skipped):** Metered agentic review could not complete; deterministic static gates completed unaffected."
}
