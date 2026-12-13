package prgateapp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// OpWorkReviewPR is the Manvi serve host-plane operation name for
	// metered multi-persona pull request reviews.
	OpWorkReviewPR = "work.review.pr"

	defaultSidecarTimeout = 3 * time.Minute
	sidecarMaxLineBytes   = 8 << 20
)

// SidecarDevMapSlice mirrors Manvi serve.PRDevMapSlice without importing Manvi.
type SidecarDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// SidecarReviewPersona mirrors Manvi serve.PRReviewPersona.
type SidecarReviewPersona struct {
	ID            string `json:"id"`
	Persona       string `json:"persona"`
	SystemPrompt  string `json:"system_prompt,omitempty"`
	Model         string `json:"model,omitempty"`
	InferenceTier string `json:"inference_tier,omitempty"`
	MaxTokens     int    `json:"max_tokens,omitempty"`
}

// SidecarBudgetEnvelope mirrors Manvi serve.PRReviewBudgetEnvelope.
type SidecarBudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	LedgerPath      string `json:"ledger_path,omitempty"`
	RunID           string `json:"run_id,omitempty"`
	EnvelopeToken   string `json:"envelope_token,omitempty"`
}

// SidecarAutoFixConfig mirrors Manvi serve.PRReviewAutoFixConfig.
type SidecarAutoFixConfig struct {
	Enabled    bool     `json:"enabled"`
	IsFork     bool     `json:"is_fork,omitempty"`
	MaxFiles   int      `json:"max_files,omitempty"`
	AllowPaths []string `json:"allow_paths,omitempty"`
}

// SidecarReviewRequest is the wire payload sent to Manvi's work.review.pr op.
// It never carries GitHub installation tokens or App private keys.
type SidecarReviewRequest struct {
	CheckoutPath    string                `json:"checkout_path"`
	BaseSHA         string                `json:"base_sha"`
	HeadSHA         string                `json:"head_sha"`
	LastReviewedSHA string                `json:"last_reviewed_sha,omitempty"`
	Repository      string                `json:"repository,omitempty"`
	PullNumber      int                   `json:"pull_number,omitempty"`
	TaskID          string                `json:"task_id,omitempty"`
	DevMapSlices    []SidecarDevMapSlice  `json:"devmap_slices,omitempty"`
	Personas        []SidecarReviewPersona `json:"personas,omitempty"`
	BudgetEnvelope  SidecarBudgetEnvelope `json:"budget_envelope"`
	Rubric          *dc.ReviewRubric      `json:"rubric,omitempty"`
	AutoFix         *SidecarAutoFixConfig `json:"auto_fix,omitempty"`
}

// SidecarInlineComment mirrors Manvi serve.PRInlineComment.
type SidecarInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// SidecarBudgetSummary mirrors Manvi serve.PRReviewBudgetSummary.
type SidecarBudgetSummary struct {
	CeilingNanoUSD  int64  `json:"ceiling_nano_usd"`
	SettledNanoUSD  int64  `json:"settled_nano_usd"`
	RetainedNanoUSD int64  `json:"retained_nano_usd,omitempty"`
	SettledCalls    int64  `json:"settled_calls"`
	InputTokens     int    `json:"input_tokens"`
	OutputTokens    int    `json:"output_tokens"`
	InferenceTier   string `json:"inference_tier"`
}

// SidecarAutoFixResult mirrors Manvi serve.PRAutoFixResult.
type SidecarAutoFixResult struct {
	Requested     bool     `json:"requested"`
	Verified      bool     `json:"verified"`
	SkippedReason string   `json:"skipped_reason,omitempty"`
	PatchDiff     string   `json:"patch_diff,omitempty"`
	FilesChanged  []string `json:"files_changed,omitempty"`
	CommitMessage string   `json:"commit_message,omitempty"`
	VerifySummary string   `json:"verify_summary,omitempty"`
}

// SidecarReviewResult mirrors Manvi serve.PRReviewResult.
type SidecarReviewResult struct {
	OK                 bool                   `json:"ok"`
	ReviewRecord       dc.ReviewRecord        `json:"review_record"`
	SigningPublicKey   string                 `json:"signing_public_key,omitempty"`
	Comments           []SidecarInlineComment `json:"comments,omitempty"`
	Summary            string                 `json:"summary"`
	ReviewedHeadSHA    string                 `json:"reviewed_head_sha"`
	IncrementalFromSHA string                 `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string               `json:"files_reviewed,omitempty"`
	FilesSkipped       []string               `json:"files_skipped,omitempty"`
	Budget             SidecarBudgetSummary   `json:"budget"`
	AutoFix            *SidecarAutoFixResult  `json:"auto_fix,omitempty"`
}

// SidecarReviewer invokes Manvi's host-plane multi-persona PR review engine.
type SidecarReviewer interface {
	ReviewPR(ctx context.Context, req SidecarReviewRequest) (SidecarReviewResult, error)
}

// UnixSocketSidecarClient bridges devcouncil-app to a pinned `manvi serve`
// sidecar over a local Unix domain socket using Manvi's NDJSON serve protocol.
//
// If SocketPath is set, it dials that pre-started Unix socket directly.
// Otherwise, if ManviBin is set, it spawns an ephemeral `manvi serve --posture host --listen <sock>`
// process with a strict allowlisted environment (no GitHub App private keys or
// installation tokens) and terminates its process group before returning.
type UnixSocketSidecarClient struct {
	SocketPath string
	ManviBin   string
	Timeout    time.Duration
}

type serveWireRequest struct {
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params,omitempty"`
}

type serveWireError struct {
	Code      string `json:"code"`
	Message   string `json:"message"`
	Retryable bool   `json:"retryable,omitempty"`
}

type serveWireResponse struct {
	ID     string          `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result,omitempty"`
	Error  *serveWireError `json:"error,omitempty"`
}

// ReviewPR executes `hello` + `work.review.pr` over the local Unix socket and
// validates the returned Ed25519-signed dc.ReviewRecord.
func (c *UnixSocketSidecarClient) ReviewPR(ctx context.Context, req SidecarReviewRequest) (SidecarReviewResult, error) {
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = defaultSidecarTimeout
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	sockPath := strings.TrimSpace(c.SocketPath)
	var cleanup func()
	if sockPath == "" {
		if strings.TrimSpace(c.ManviBin) == "" {
			return SidecarReviewResult{}, errors.New("manvi sidecar socket_path or manvi_bin is not configured")
		}
		var err error
		sockPath, cleanup, err = startEphemeralManviSidecar(runCtx, c.ManviBin, req.CheckoutPath)
		if err != nil {
			return SidecarReviewResult{}, err
		}
		defer cleanup()
	}

	var dialer net.Dialer
	conn, err := dialer.DialContext(runCtx, "unix", sockPath)
	if err != nil {
		return SidecarReviewResult{}, fmt.Errorf("dial manvi serve unix socket: %w", err)
	}
	defer conn.Close()

	if deadline, ok := runCtx.Deadline(); ok {
		_ = conn.SetDeadline(deadline)
	}

	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 0, 64*1024), sidecarMaxLineBytes)
	enc := json.NewEncoder(conn)

	roundTrip := func(id, op string, params any) (json.RawMessage, error) {
		if err := enc.Encode(serveWireRequest{ID: id, Op: op, Params: params}); err != nil {
			return nil, fmt.Errorf("send %s: %w", op, err)
		}
		if !scanner.Scan() {
			if err := scanner.Err(); err != nil {
				return nil, fmt.Errorf("read %s response: %w", op, err)
			}
			return nil, fmt.Errorf("manvi sidecar closed connection during %s", op)
		}
		var resp serveWireResponse
		if err := json.Unmarshal(scanner.Bytes(), &resp); err != nil {
			return nil, fmt.Errorf("decode %s response: %w", op, err)
		}
		if !resp.OK {
			if resp.Error != nil {
				return nil, fmt.Errorf("manvi %s failed (%s): %s", op, resp.Error.Code, resp.Error.Message)
			}
			return nil, fmt.Errorf("manvi %s failed", op)
		}
		return resp.Result, nil
	}

	if _, err := roundTrip("hello-1", "hello", map[string]any{
		"protocol": 1,
		"host":     "devcouncil-app",
	}); err != nil {
		return SidecarReviewResult{}, err
	}

	rawResult, err := roundTrip("review-1", OpWorkReviewPR, req)
	if err != nil {
		return SidecarReviewResult{}, err
	}

	var out SidecarReviewResult
	if err := json.Unmarshal(rawResult, &out); err != nil {
		return SidecarReviewResult{}, fmt.Errorf("decode work.review.pr result: %w", err)
	}
	if err := out.ReviewRecord.Validate(); err != nil {
		return SidecarReviewResult{}, fmt.Errorf("invalid dc.ReviewRecord from sidecar: %w", err)
	}
	return out, nil
}

// startEphemeralManviSidecar spawns a pinned `manvi serve --posture host --listen <sock>`
// inside a mode-0700 temp directory using allowlistedSubprocessEnv so GitHub
// App private keys and installation tokens never enter the sidecar environment.
func startEphemeralManviSidecar(ctx context.Context, manviBin, checkoutPath string) (string, func(), error) {
	if checkoutPath != "" {
		if err := ensurePathOutside(checkoutPath, manviBin); err != nil {
			return "", nil, err
		}
	}
	sockDir, err := os.MkdirTemp("", "mf-*")
	if err != nil {
		return "", nil, fmt.Errorf("create manvi socket dir: %w", err)
	}
	if err := os.Chmod(sockDir, 0o700); err != nil {
		_ = os.RemoveAll(sockDir)
		return "", nil, err
	}
	homeDir := filepath.Join(sockDir, "home")
	tmpDir := filepath.Join(sockDir, "tmp")
	for _, d := range []string{homeDir, tmpDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			_ = os.RemoveAll(sockDir)
			return "", nil, err
		}
	}
	sockPath := filepath.Join(sockDir, "serve.sock")

	// Credential isolation: start from strict allowlist and pass ONLY AWS
	// Bedrock runtime env vars if present — NEVER GitHub tokens or webhook secrets.
	env := allowlistedSubprocessEnv(homeDir, tmpDir)
	for _, key := range []string{
		"AWS_REGION",
		"AWS_DEFAULT_REGION",
		"AWS_ACCESS_KEY_ID",
		"AWS_SECRET_ACCESS_KEY",
		"AWS_SESSION_TOKEN",
		"AWS_BEARER_TOKEN_BEDROCK",
		"MANVI_VERIFY_BINARY",
		"MANVI_MAP_BINARY",
	} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}

	cmd := exec.CommandContext(ctx, manviBin, "serve", "--posture", "host", "--listen", sockPath, "--idle-exit", "2m")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = sockDir
	cmd.Env = env
	if err := cmd.Start(); err != nil {
		_ = os.RemoveAll(sockDir)
		return "", nil, fmt.Errorf("start manvi serve sidecar: %w", err)
	}

	cleanup := func() {
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = cmd.Wait()
		_ = os.RemoveAll(sockDir)
	}

	// Wait briefly for the Unix socket to become ready.
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		if ctx.Err() != nil {
			cleanup()
			return "", nil, ctx.Err()
		}
		if _, statErr := os.Stat(sockPath); statErr == nil {
			return sockPath, cleanup, nil
		}
		time.Sleep(25 * time.Millisecond)
	}
	cleanup()
	return "", nil, errors.New("timed out waiting for manvi serve unix socket")
}
