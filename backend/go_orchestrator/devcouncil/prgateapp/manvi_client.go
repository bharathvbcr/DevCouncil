package prgateapp

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// OpManviHello negotiates the Manvi serve NDJSON protocol version.
	OpManviHello = "hello"
	// OpManviWorkReviewPR matches Manvi's `serve.OpWorkReviewPR`.
	OpManviWorkReviewPR = "work.review.pr"
	// InferenceTierFlex is the synchronous AWS Bedrock flex tier for interactive reviews.
	InferenceTierFlex = "flex"
	// InferenceTierBatch is the asynchronous AWS Bedrock batch tier for deferred sweeps.
	InferenceTierBatch = "batch"

	defaultManviTimeout = 3 * time.Minute
	maxManviReplyBytes  = 8 << 20
)

// PRDevMapSlice mirrors `Manvi/manvi/serve.PRDevMapSlice`.
type PRDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// PRReviewPersona mirrors `Manvi/manvi/serve.PRReviewPersona`.
type PRReviewPersona struct {
	ID            string `json:"id"`
	Persona       string `json:"persona"`
	SystemPrompt  string `json:"system_prompt,omitempty"`
	Model         string `json:"model,omitempty"`
	InferenceTier string `json:"inference_tier,omitempty"`
	MaxTokens     int    `json:"max_tokens,omitempty"`
}

// PRReviewAutoFixConfig mirrors `Manvi/manvi/serve.PRReviewAutoFixConfig`.
type PRReviewAutoFixConfig struct {
	Enabled    bool     `json:"enabled"`
	IsFork     bool     `json:"is_fork,omitempty"`
	MaxFiles   int      `json:"max_files,omitempty"`
	AllowPaths []string `json:"allow_paths,omitempty"`
}

// PRReviewParams mirrors `Manvi/manvi/serve.PRReviewParams` for `work.review.pr`.
type PRReviewParams struct {
	CheckoutPath    string                 `json:"checkout_path"`
	BaseSHA         string                 `json:"base_sha"`
	HeadSHA         string                 `json:"head_sha"`
	LastReviewedSHA string                 `json:"last_reviewed_sha,omitempty"`
	Repository      string                 `json:"repository,omitempty"`
	PullNumber      int                    `json:"pull_number,omitempty"`
	TaskID          string                 `json:"task_id,omitempty"`
	DevMapSlices    []PRDevMapSlice        `json:"devmap_slices,omitempty"`
	Personas        []PRReviewPersona      `json:"personas,omitempty"`
	BudgetEnvelope  PRReviewBudgetEnvelope `json:"budget_envelope"`
	Rubric          *dc.ReviewRubric       `json:"rubric,omitempty"`
	AutoFix         *PRReviewAutoFixConfig `json:"auto_fix,omitempty"`
}

// PRInlineComment mirrors `Manvi/manvi/serve.PRInlineComment`.
type PRInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// PRReviewBudgetSummary mirrors `Manvi/manvi/serve.PRReviewBudgetSummary`.
type PRReviewBudgetSummary struct {
	CeilingNanoUSD  int64  `json:"ceiling_nano_usd"`
	SettledNanoUSD  int64  `json:"settled_nano_usd"`
	RetainedNanoUSD int64  `json:"retained_nano_usd,omitempty"`
	SettledCalls    int64  `json:"settled_calls"`
	InputTokens     int    `json:"input_tokens"`
	OutputTokens    int    `json:"output_tokens"`
	InferenceTier   string `json:"inference_tier"`
}

// PRAutoFixResult mirrors `Manvi/manvi/serve.PRAutoFixResult`.
type PRAutoFixResult struct {
	Requested     bool                `json:"requested"`
	Verified      bool                `json:"verified"`
	SkippedReason string              `json:"skipped_reason,omitempty"`
	PatchDiff     string              `json:"patch_diff,omitempty"`
	FilesChanged  []string            `json:"files_changed,omitempty"`
	FileUpdates   []AutoFixFileUpdate `json:"file_updates,omitempty"`
	CommitMessage string              `json:"commit_message,omitempty"`
	VerifySummary string              `json:"verify_summary,omitempty"`
}

// PRReviewResult mirrors `Manvi/manvi/serve.PRReviewResult`.
type PRReviewResult struct {
	OK                 bool                  `json:"ok"`
	ReviewRecord       dc.ReviewRecord       `json:"review_record"`
	SigningPublicKey   string                `json:"signing_public_key,omitempty"`
	Comments           []PRInlineComment     `json:"comments,omitempty"`
	Summary            string                `json:"summary"`
	ReviewedHeadSHA    string                `json:"reviewed_head_sha"`
	IncrementalFromSHA string                `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string              `json:"files_reviewed,omitempty"`
	FilesSkipped       []string              `json:"files_skipped,omitempty"`
	Budget             PRReviewBudgetSummary `json:"budget"`
	AutoFix            *PRAutoFixResult      `json:"auto_fix,omitempty"`
}

// AgenticReviewer invokes Manvi's `work.review.pr` engine on the flex tier.
type AgenticReviewer interface {
	ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error)
}

// BatchReviewSubmission describes a deferred/scheduled PR review routed to
// Manvi's asynchronous AWS Bedrock batch tier (`manvi/batch/bedrock`).
type BatchReviewSubmission struct {
	JobID          string                 `json:"job_id"`
	Repository     string                 `json:"repository"`
	PullNumber     int                    `json:"pull_number"`
	BaseSHA        string                 `json:"base_sha"`
	HeadSHA        string                 `json:"head_sha"`
	CheckoutPath   string                 `json:"checkout_path,omitempty"`
	BudgetEnvelope PRReviewBudgetEnvelope `json:"budget_envelope"`
	InferenceTier  string                 `json:"inference_tier"`
}

// BatchReviewReceipt confirms asynchronous Bedrock batch submission.
type BatchReviewReceipt struct {
	BatchID string `json:"batch_id"`
	Status  string `json:"status"`
}

// BatchReviewSubmitter enqueues non-urgent or deferred review jobs onto Manvi's
// asynchronous Bedrock batch tier without blocking interactive flex workers.
type BatchReviewSubmitter interface {
	SubmitBatchReview(ctx context.Context, req BatchReviewSubmission) (BatchReviewReceipt, error)
}

// ManviServeClient invokes a pinned `manvi serve` binary over NDJSON stdio.
//
// Security invariants:
//   - Subprocess environment is strictly allowlisted (AWS Bedrock/region vars
//     only; NEVER GitHub tokens, webhook secrets, relay secrets, or App private
//     key paths).
//   - Refuses unbudgeted calls (`BudgetEnvelope.MaxSpendNanoUSD <= 0`) before
//     spawning `manvi serve`.
//   - Refuses binaries located inside the untrusted checkout directory.
type ManviServeClient struct {
	ManviBin  string
	ExtraArgs []string
	Timeout   time.Duration
}

type manviNDJSONRequest struct {
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params,omitempty"`
}

type manviNDJSONError struct {
	Code      string `json:"code"`
	Message   string `json:"message"`
	Retryable bool   `json:"retryable,omitempty"`
}

type manviNDJSONResponse struct {
	ID     string            `json:"id"`
	OK     bool              `json:"ok"`
	Result json.RawMessage   `json:"result,omitempty"`
	Error  *manviNDJSONError `json:"error,omitempty"`
}

// ReviewPR executes `hello` followed by `work.review.pr` over `manvi serve`
// NDJSON stdio and decodes the structured PRReviewResult.
func (c *ManviServeClient) ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error) {
	if strings.TrimSpace(c.ManviBin) == "" {
		return PRReviewResult{}, errors.New("manvi binary path is not configured")
	}
	if !params.BudgetEnvelope.Valid() {
		return PRReviewResult{}, errors.New("work.review.pr requires positive budget_envelope.max_spend_nano_usd")
	}
	if strings.TrimSpace(params.CheckoutPath) != "" {
		if err := ensurePathOutside(params.CheckoutPath, c.ManviBin); err != nil {
			return PRReviewResult{}, err
		}
	}

	timeout := c.Timeout
	if timeout <= 0 {
		timeout = defaultManviTimeout
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	// Encode two NDJSON requests: hello + work.review.pr.
	var stdinBuf bytes.Buffer
	enc := json.NewEncoder(&stdinBuf)
	if err := enc.Encode(manviNDJSONRequest{
		ID:     "1",
		Op:     OpManviHello,
		Params: map[string]any{"min_version": 1, "max_version": 1},
	}); err != nil {
		return PRReviewResult{}, fmt.Errorf("encode manvi hello: %w", err)
	}
	if err := enc.Encode(manviNDJSONRequest{
		ID:     "2",
		Op:     OpManviWorkReviewPR,
		Params: params,
	}); err != nil {
		return PRReviewResult{}, fmt.Errorf("encode manvi work.review.pr: %w", err)
	}

	args := append([]string{"serve"}, c.ExtraArgs...)
	cmd := exec.CommandContext(runCtx, c.ManviBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Env = allowlistedManviEnv()
	cmd.Stdin = &stdinBuf

	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return PRReviewResult{}, fmt.Errorf("manvi serve timed out after %s", timeout)
	}

	// Parse NDJSON response lines.
	scanner := bufio.NewScanner(bytes.NewReader(stdout.Bytes()))
	scanner.Buffer(make([]byte, 64*1024), maxManviReplyBytes)

	var reviewResp *manviNDJSONResponse
	for scanner.Scan() {
		line := bytes.TrimSpace(scanner.Bytes())
		if len(line) == 0 {
			continue
		}
		var resp manviNDJSONResponse
		if err := json.Unmarshal(line, &resp); err != nil {
			return PRReviewResult{}, fmt.Errorf("decode manvi serve NDJSON line: %w", err)
		}
		if resp.ID == "1" {
			if !resp.OK {
				msg := "hello failed"
				if resp.Error != nil {
					msg = resp.Error.Code + ": " + resp.Error.Message
				}
				return PRReviewResult{}, fmt.Errorf("manvi serve hello failed: %s", msg)
			}
			continue
		}
		if resp.ID == "2" {
			copyResp := resp
			reviewResp = &copyResp
			break
		}
	}
	if err := scanner.Err(); err != nil {
		return PRReviewResult{}, fmt.Errorf("scan manvi serve output: %w", err)
	}
	if reviewResp == nil {
		if runErr != nil {
			return PRReviewResult{}, fmt.Errorf("manvi serve exited without response: %w", runErr)
		}
		return PRReviewResult{}, errors.New("manvi serve returned no work.review.pr response")
	}
	if !reviewResp.OK {
		if reviewResp.Error != nil {
			return PRReviewResult{}, fmt.Errorf("manvi work.review.pr failed (%s): %s", reviewResp.Error.Code, reviewResp.Error.Message)
		}
		return PRReviewResult{}, errors.New("manvi work.review.pr returned ok=false")
	}
	var out PRReviewResult
	if err := json.Unmarshal(reviewResp.Result, &out); err != nil {
		return PRReviewResult{}, fmt.Errorf("decode work.review.pr result: %w", err)
	}
	return out, nil
}

// allowlistedManviEnv builds a strict allowlist environment for `manvi serve`.
// It NEVER passes GitHub installation tokens, webhook secrets, relay tokens, or
// GitHub App private key paths.
func allowlistedManviEnv() []string {
	allowed := []string{
		"PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ",
		"AWS_REGION", "AWS_DEFAULT_REGION", "AWS_PROFILE", "AWS_ROLE_ARN",
		"AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
		"AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_EC2_METADATA_DISABLED",
		"MANVI_SIGNING_KEY_FILE", "MANVI_BEDROCK_MODEL",
	}
	var env []string
	for _, k := range allowed {
		if v := os.Getenv(k); v != "" {
			env = append(env, k+"="+v)
		}
	}
	env = append(env, "GOTOOLCHAIN=local")
	return env
}
