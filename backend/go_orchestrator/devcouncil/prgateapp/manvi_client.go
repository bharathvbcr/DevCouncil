package prgateapp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// OpManviHello negotiates the Manvi serve NDJSON protocol version.
	OpManviHello = "hello"
	// OpManviWorkReviewPR invokes Manvi's metered multi-persona PR review engine.
	OpManviWorkReviewPR = "work.review.pr"
	// ManviServeProtocolVersion is the NDJSON protocol version spoken by manvi serve.
	ManviServeProtocolVersion = 1
	// maxManviWireLineBytes matches manvi/serve/server.go maxLineBytes (8 MiB).
	maxManviWireLineBytes = 8 << 20
	// defaultManviCallTimeout bounds a single work.review.pr RPC if ctx has no deadline.
	defaultManviCallTimeout = 10 * time.Minute
)

// PRDevMapSlice mirrors Manvi's serve.PRDevMapSlice over the NDJSON wire
// protocol without introducing a Go module dependency on Manvi.
type PRDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// PRReviewPersona mirrors Manvi's serve.PRReviewPersona.
type PRReviewPersona struct {
	ID            string `json:"id"`
	Persona       string `json:"persona"`
	SystemPrompt  string `json:"system_prompt,omitempty"`
	Model         string `json:"model,omitempty"`
	InferenceTier string `json:"inference_tier,omitempty"`
	MaxTokens     int    `json:"max_tokens,omitempty"`
}

// PRReviewBudgetEnvelope mirrors Manvi's serve.PRReviewBudgetEnvelope.
// MaxSpendNanoUSD MUST be strictly positive (> 0).
type PRReviewBudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	LedgerPath      string `json:"ledger_path,omitempty"`
	RunID           string `json:"run_id,omitempty"`
	EnvelopeToken   string `json:"envelope_token,omitempty"`
}

// PRReviewParams mirrors Manvi's serve.PRReviewParams for work.review.pr.
type PRReviewParams struct {
	CheckoutPath    string                 `json:"checkout_path"`
	BaseSHA         string                 `json:"base_sha"`
	HeadSHA         string                 `json:"head_sha"`
	LastReviewedSHA string                 `json:"last_reviewed_sha,omitempty"`
	Repository      string                 `json:"repository,omitempty"`
	PullNumber      int                    `json:"pull_number,omitempty"`
	Title           string                 `json:"title,omitempty"`
	Description     string                 `json:"description,omitempty"`
	TaskID          string                 `json:"task_id,omitempty"`
	DevMapSlices    []PRDevMapSlice        `json:"devmap_slices,omitempty"`
	Personas        []PRReviewPersona      `json:"personas,omitempty"`
	BudgetEnvelope  PRReviewBudgetEnvelope `json:"budget_envelope"`
	Rubric          *dc.ReviewRubric       `json:"rubric,omitempty"`
}

// PRInlineComment mirrors Manvi's serve.PRInlineComment.
type PRInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// PRReviewVerdict mirrors Manvi's serve.PRReviewVerdict.
type PRReviewVerdict struct {
	Recommendation string   `json:"recommendation"`
	DecidedBy      []string `json:"decided_by"`
}

// PRFileOmission mirrors Manvi's serve.PRFileOmission.
type PRFileOmission struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
}

// PRReviewAttestation mirrors Manvi's serve.PRReviewAttestation byte-for-byte
// so canonical JSON marshaling matches VerifyPRReviewAttestation.
type PRReviewAttestation struct {
	Schema             string           `json:"schema"`
	RecordSignature    string           `json:"record_signature"`
	Repository         string           `json:"repository,omitempty"`
	PullNumber         int              `json:"pull_number,omitempty"`
	BaseSHA            string           `json:"base_sha"`
	MergeBaseSHA       string           `json:"merge_base_sha"`
	HeadSHA            string           `json:"head_sha"`
	PRGateSHA256       string           `json:"pr_gate_sha256"`
	PRGateOutcome      string           `json:"pr_gate_outcome"`
	Verdict            PRReviewVerdict  `json:"verdict"`
	FilesOmitted       []PRFileOmission `json:"files_omitted"`
	UnanchoredFindings []string         `json:"unanchored_findings"`
	FindingsOverCap    int              `json:"findings_over_cap"`
	ReviewersAtCap     int              `json:"reviewers_at_cap"`
	IncrementalFromSHA string           `json:"incremental_from_sha"`
	FilesSkipped       []string         `json:"files_skipped"`
	KeyID              string           `json:"key_id"`
	Signature          string           `json:"signature"`
}

// PRReviewBudgetSummary mirrors Manvi's serve.PRReviewBudgetSummary.
type PRReviewBudgetSummary struct {
	CeilingNanoUSD  int64  `json:"ceiling_nano_usd"`
	SettledNanoUSD  int64  `json:"settled_nano_usd"`
	ReviewNanoUSD   *int64 `json:"review_nano_usd,omitempty"`
	RetainedNanoUSD int64  `json:"retained_nano_usd,omitempty"`
	SettledCalls    int64  `json:"settled_calls"`
	InputTokens     int    `json:"input_tokens"`
	OutputTokens    int    `json:"output_tokens"`
	InferenceTier   string `json:"inference_tier"`
}

// PRReviewResult mirrors Manvi's serve.PRReviewResult returned by work.review.pr.
type PRReviewResult struct {
	OK                 bool                  `json:"ok"`
	ReviewRecord       dc.ReviewRecord       `json:"review_record"`
	SigningPublicKey   string                `json:"signing_public_key,omitempty"`
	Comments           []PRInlineComment     `json:"comments,omitempty"`
	Summary            string                `json:"summary"`
	ReviewedHeadSHA    string                `json:"reviewed_head_sha"`
	IncrementalFromSHA string                `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string              `json:"files_reviewed,omitempty"`
	FilesOmitted       []PRFileOmission      `json:"files_omitted,omitempty"`
	FilesSkipped       []string              `json:"files_skipped,omitempty"`
	UnanchoredFindings []string              `json:"unanchored_findings,omitempty"`
	FindingsOverCap    int                   `json:"findings_over_cap,omitempty"`
	ReviewersAtCap     int                   `json:"reviewers_at_cap,omitempty"`
	Redaction          string                `json:"redaction,omitempty"`
	PRGate             *prgate.Report        `json:"pr_gate,omitempty"`
	Verdict            *PRReviewVerdict      `json:"verdict,omitempty"`
	Attestation        *PRReviewAttestation  `json:"attestation,omitempty"`
	Budget             PRReviewBudgetSummary `json:"budget"`
}

// AgenticReviewer invokes Manvi's work.review.pr engine for a pull request.
type AgenticReviewer interface {
	ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error)
}

// ManviServeClient communicates with a co-located `manvi serve --listen` Unix
// domain socket (preferred) or spawns `manvi serve` as a stdio child process
// over the pure-Go NDJSON wire protocol.
//
// Security invariant: never forwards GitHub installation tokens, webhook
// secrets, or relay HMAC secrets to `manvi serve`.
type ManviServeClient struct {
	// SocketPath is the absolute path to a co-located `manvi serve --listen`
	// Unix domain socket. When set, SocketPath is used instead of BinaryPath.
	SocketPath string
	// BinaryPath is the path to the pinned `manvi` binary used to spawn a
	// short-lived `manvi serve --posture host` stdio child process when
	// SocketPath is empty.
	BinaryPath string
	// ExtraEnv optionally supplies additional non-secret environment variables
	// for the stdio child process (e.g., AWS_REGION, MANVI_PR_REVIEW_SIGNING_KEY_FILE).
	// Webhook, GitHub, and relay secrets are explicitly scrubbed even if present.
	ExtraEnv []string
	// Timeout bounds one ReviewPR call when ctx carries no earlier deadline.
	Timeout time.Duration

	seq atomic.Uint64
}

type manviWireRequest struct {
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params,omitempty"`
}

type manviWireError struct {
	Code      string `json:"code"`
	Message   string `json:"message"`
	Retryable bool   `json:"retryable,omitempty"`
}

type manviWireResponse struct {
	ID     string          `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result,omitempty"`
	Error  *manviWireError `json:"error,omitempty"`
}

// ReviewPR performs a `hello` handshake and invokes `work.review.pr` over
// NDJSON RPC, returning the decoded PRReviewResult.
func (c *ManviServeClient) ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error) {
	if params.BudgetEnvelope.MaxSpendNanoUSD <= 0 {
		return PRReviewResult{}, errors.New("refusing work.review.pr without a positive max_spend_nano_usd budget envelope")
	}
	if strings.TrimSpace(params.CheckoutPath) == "" {
		return PRReviewResult{}, errors.New("checkout_path is required for work.review.pr")
	}

	callCtx := ctx
	var cancel context.CancelFunc
	if _, hasDeadline := ctx.Deadline(); !hasDeadline {
		timeout := c.Timeout
		if timeout <= 0 {
			timeout = defaultManviCallTimeout
		}
		callCtx, cancel = context.WithTimeout(ctx, timeout)
		defer cancel()
	}

	if sock := strings.TrimSpace(c.SocketPath); sock != "" {
		return c.callOverSocket(callCtx, sock, params)
	}
	if bin := strings.TrimSpace(c.BinaryPath); bin != "" {
		return c.callOverStdio(callCtx, bin, params)
	}
	return PRReviewResult{}, errors.New("manvi serve client has neither SocketPath nor BinaryPath configured")
}

func (c *ManviServeClient) callOverSocket(ctx context.Context, socketPath string, params PRReviewParams) (PRReviewResult, error) {
	if !filepath.IsAbs(socketPath) || strings.ContainsRune(socketPath, '\x00') {
		return PRReviewResult{}, fmt.Errorf("manvi serve socket path must be absolute: %q", socketPath)
	}
	var dialer net.Dialer
	conn, err := dialer.DialContext(ctx, "unix", filepath.Clean(socketPath))
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("dial manvi serve socket %q: %w", socketPath, err)
	}
	defer conn.Close()

	if deadline, ok := ctx.Deadline(); ok {
		_ = conn.SetDeadline(deadline)
	}
	stopWatch := context.AfterFunc(ctx, func() {
		_ = conn.SetDeadline(time.Now())
	})
	defer stopWatch()

	return c.runSession(conn, conn, params)
}

func (c *ManviServeClient) callOverStdio(ctx context.Context, binaryPath string, params PRReviewParams) (PRReviewResult, error) {
	if err := ensurePathOutside(params.CheckoutPath, binaryPath); err != nil {
		return PRReviewResult{}, err
	}
	cmd := exec.CommandContext(ctx, binaryPath, "serve", "--posture", "host")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Env = manviSubprocessEnv(c.ExtraEnv)

	stdin, err := cmd.StdinPipe()
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("manvi serve stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("manvi serve stdout pipe: %w", err)
	}
	if err := cmd.Start(); err != nil {
		return PRReviewResult{}, fmt.Errorf("start manvi serve: %w", err)
	}

	res, callErr := c.runSession(stdout, stdin, params)
	_ = stdin.Close()
	waitErr, timedOut := proc.RunBounded(ctx, cmd.Wait)
	if callErr != nil {
		return PRReviewResult{}, callErr
	}
	if timedOut {
		return PRReviewResult{}, errors.New("manvi serve did not exit within deadline")
	}
	if waitErr != nil {
		// If we already got a valid response, ignore non-zero exit on pipe close.
		if res.ReviewedHeadSHA == "" {
			return PRReviewResult{}, fmt.Errorf("manvi serve exited with error: %w", waitErr)
		}
	}
	return res, nil
}

func (c *ManviServeClient) runSession(r io.Reader, w io.Writer, params PRReviewParams) (PRReviewResult, error) {
	br := bufio.NewReaderSize(r, 64*1024)

	// Step 1: Protocol version negotiation via `hello`.
	helloID := c.nextID("hello")
	helloResp, err := roundTripNDJSON(br, w, manviWireRequest{
		ID: helloID,
		Op: OpManviHello,
		Params: map[string]any{
			"protocol": ManviServeProtocolVersion,
			"host":     "devcouncil-app",
		},
	})
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("manvi serve hello: %w", err)
	}
	if !helloResp.OK {
		return PRReviewResult{}, formatWireError("hello", helloResp.Error)
	}

	// Step 2: Execute `work.review.pr`.
	reviewID := c.nextID("review")
	reviewResp, err := roundTripNDJSON(br, w, manviWireRequest{
		ID:     reviewID,
		Op:     OpManviWorkReviewPR,
		Params: params,
	})
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("manvi serve %s: %w", OpManviWorkReviewPR, err)
	}
	if !reviewResp.OK {
		return PRReviewResult{}, formatWireError(OpManviWorkReviewPR, reviewResp.Error)
	}
	var out PRReviewResult
	if err := json.Unmarshal(reviewResp.Result, &out); err != nil {
		return PRReviewResult{}, fmt.Errorf("decode %s result: %w", OpManviWorkReviewPR, err)
	}
	return out, nil
}

func (c *ManviServeClient) nextID(prefix string) string {
	return fmt.Sprintf("dc-%s-%d", prefix, c.seq.Add(1))
}

func roundTripNDJSON(br *bufio.Reader, w io.Writer, req manviWireRequest) (manviWireResponse, error) {
	line, err := json.Marshal(req)
	if err != nil {
		return manviWireResponse{}, fmt.Errorf("marshal request: %w", err)
	}
	line = append(line, '\n')
	if _, err := w.Write(line); err != nil {
		return manviWireResponse{}, fmt.Errorf("write request: %w", err)
	}

	raw, err := readBoundedLine(br, maxManviWireLineBytes)
	if err != nil {
		return manviWireResponse{}, fmt.Errorf("read response: %w", err)
	}
	var resp manviWireResponse
	if err := json.Unmarshal(raw, &resp); err != nil {
		return manviWireResponse{}, fmt.Errorf("decode response: %w", err)
	}
	if resp.ID != req.ID {
		return manviWireResponse{}, fmt.Errorf("response id mismatch: got %q, want %q", resp.ID, req.ID)
	}
	return resp, nil
}

func readBoundedLine(br *bufio.Reader, maxBytes int) ([]byte, error) {
	var buf []byte
	for {
		chunk, isPrefix, err := br.ReadLine()
		if err != nil {
			return nil, err
		}
		if len(buf)+len(chunk) > maxBytes {
			return nil, fmt.Errorf("NDJSON line exceeds %d byte limit", maxBytes)
		}
		buf = append(buf, chunk...)
		if !isPrefix {
			return buf, nil
		}
	}
}

func formatWireError(op string, e *manviWireError) error {
	if e == nil {
		return fmt.Errorf("manvi serve %s failed with empty error", op)
	}
	return fmt.Errorf("manvi serve %s failed [%s]: %s", op, e.Code, e.Message)
}

// manviSubprocessEnv builds a clean allowlisted environment for spawning
// `manvi serve` as a child process, explicitly excluding GitHub App credentials,
// webhook secrets, and relay HMAC secrets.
func manviSubprocessEnv(extra []string) []string {
	var env []string
	for _, key := range []string{
		"PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ",
		"AWS_REGION", "AWS_DEFAULT_REGION", "AWS_PROFILE", "AWS_ACCESS_KEY_ID",
		"AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_WEB_IDENTITY_TOKEN_FILE",
		"AWS_ROLE_ARN", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
		"MANVI_PR_REVIEW_SIGNING_KEY_FILE", "MANVI_MAP_BINARY",
		"MANVI_VERIFY_BINARY", "MANVI_REDACT_BINARY",
	} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}
	for _, kv := range extra {
		k, _, ok := strings.Cut(kv, "=")
		if !ok {
			continue
		}
		upper := strings.ToUpper(strings.TrimSpace(k))
		if strings.Contains(upper, "WEBHOOK_SECRET") ||
			strings.Contains(upper, "RELAY_TOKEN") ||
			strings.Contains(upper, "PR_GATE_APP_SECRET") ||
			strings.Contains(upper, "APP_PRIVATE_KEY") ||
			strings.Contains(upper, "INSTALL_TOKEN") ||
			strings.Contains(upper, "GITHUB_TOKEN") {
			continue
		}
		env = append(env, kv)
	}
	return env
}
