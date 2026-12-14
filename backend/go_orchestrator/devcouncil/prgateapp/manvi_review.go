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
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	manviOpReviewPR            = "work.review.pr"
	manviOpReviewPRBatchSubmit = "work.review.pr.batch.submit"
	manviOpReviewPRBatchPoll   = "work.review.pr.batch.poll"
	maxManviRPCOutputBytes     = 8 << 20
)

// ManviReviewClient invokes a pinned `manvi serve` binary over stdio NDJSON for
// synchronous flex reviews (`work.review.pr`) and asynchronous Bedrock Batch
// reviews (`work.review.pr.batch.submit` / `work.review.pr.batch.poll`).
// Manvi never receives GitHub credentials.
type ManviReviewClient struct {
	ManviBin        string
	BatchBucket     string
	BatchRoleARN    string
	BatchStateDir   string
	BatchRegion     string
	Timeout         time.Duration
	MaxSpendNanoUSD int64
}

type manviServeRequest struct {
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params,omitempty"`
}

type manviServeResponse struct {
	ID     string          `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result,omitempty"`
	Error  *struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error,omitempty"`
}

type manviPRReviewResult struct {
	OK       bool   `json:"ok"`
	Summary  string `json:"summary"`
	Comments []struct {
		Path     string `json:"path"`
		Line     int    `json:"line"`
		Severity string `json:"severity"`
		Persona  string `json:"persona"`
		Body     string `json:"body"`
	} `json:"comments"`
	Budget struct {
		SettledNanoUSD int64  `json:"settled_nano_usd"`
		InferenceTier  string `json:"inference_tier"`
	} `json:"budget"`
}

type manviBatchSubmitResult struct {
	OK      bool   `json:"ok"`
	JobARN  string `json:"job_arn"`
	JobName string `json:"job_name"`
	Status  string `json:"status"`
}

type manviBatchPollResult struct {
	OK      bool                 `json:"ok"`
	JobARN  string               `json:"job_arn"`
	Status  string               `json:"status"`
	Done    bool                 `json:"done"`
	Message string               `json:"message,omitempty"`
	Review  *manviPRReviewResult `json:"review,omitempty"`
}

func (c *ManviReviewClient) callServe(ctx context.Context, op string, params any, out any) error {
	bin := strings.TrimSpace(c.ManviBin)
	if bin == "" {
		return errors.New("manvi binary path is not configured")
	}
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	reqLine, err := json.Marshal(manviServeRequest{
		ID:     "prgateapp-1",
		Op:     op,
		Params: params,
	})
	if err != nil {
		return fmt.Errorf("marshal manvi serve request: %w", err)
	}
	reqLine = append(reqLine, '\n')

	cmd := exec.CommandContext(runCtx, bin, "serve", "--posture", "host")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Stdin = bytes.NewReader(reqLine)
	cmd.Env = c.manviEnv()

	stdout := &proc.CappedBuffer{Limit: maxManviRPCOutputBytes}
	stderr := &proc.CappedBuffer{Limit: 1 << 20}
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return fmt.Errorf("manvi serve %s timed out", op)
	}
	if runErr != nil && len(stdout.Bytes()) == 0 {
		return fmt.Errorf("manvi serve %s failed: %w", op, runErr)
	}

	scanner := bufio.NewScanner(bytes.NewReader(stdout.Bytes()))
	scanner.Buffer(make([]byte, 0, 64*1024), maxManviRPCOutputBytes)
	for scanner.Scan() {
		line := bytes.TrimSpace(scanner.Bytes())
		if len(line) == 0 {
			continue
		}
		var resp manviServeResponse
		if err := json.Unmarshal(line, &resp); err != nil {
			return fmt.Errorf("decode manvi serve response: %w", err)
		}
		if resp.ID != "prgateapp-1" {
			continue
		}
		if !resp.OK {
			if resp.Error != nil {
				return fmt.Errorf("manvi %s (%s): %s", op, resp.Error.Code, resp.Error.Message)
			}
			return fmt.Errorf("manvi %s returned ok=false", op)
		}
		if out != nil {
			if err := json.Unmarshal(resp.Result, out); err != nil {
				return fmt.Errorf("decode manvi %s result: %w", op, err)
			}
		}
		return nil
	}
	return fmt.Errorf("manvi serve %s returned no matching response", op)
}

func (c *ManviReviewClient) manviEnv() []string {
	// Pass minimal host environment + Bedrock Batch configuration; never pass
	// GitHub App secrets or installation tokens to Manvi.
	allowedKeys := []string{
		"PATH", "HOME", "TMPDIR", "USER",
		"AWS_REGION", "AWS_DEFAULT_REGION",
		"AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN",
		"AWS_PROFILE", "AWS_BEARER_TOKEN_BEDROCK",
		"MANVI_VERIFY_BINARY", "MANVI_MAP_BINARY",
	}
	env := make([]string, 0, len(allowedKeys)+5)
	for _, k := range allowedKeys {
		if v, ok := os.LookupEnv(k); ok && v != "" {
			env = append(env, k+"="+v)
		}
	}
	env = append(env, "MANVI_HARNESS_INIT_ENABLED=false")
	if strings.TrimSpace(c.BatchBucket) != "" {
		env = append(env, "MANVI_BEDROCK_BATCH_BUCKET="+strings.TrimSpace(c.BatchBucket))
	}
	if strings.TrimSpace(c.BatchRoleARN) != "" {
		env = append(env, "MANVI_BEDROCK_BATCH_ROLE_ARN="+strings.TrimSpace(c.BatchRoleARN))
	}
	if strings.TrimSpace(c.BatchStateDir) != "" {
		env = append(env, "MANVI_BEDROCK_BATCH_STATE_DIR="+strings.TrimSpace(c.BatchStateDir))
	}
	if strings.TrimSpace(c.BatchRegion) != "" {
		env = append(env, "MANVI_BEDROCK_BATCH_REGION="+strings.TrimSpace(c.BatchRegion))
	}
	return env
}

func (c *ManviReviewClient) cloneForReview(ctx context.Context, req ReviewRequest) (repoDir string, cleanup func(), err error) {
	workDir, err := os.MkdirTemp("", "devcouncil-review-*")
	if err != nil {
		return "", nil, err
	}
	cleanup = func() { _ = os.RemoveAll(workDir) }
	repoDir = filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			cleanup()
			return "", nil, err
		}
	}

	baseEnv := allowlistedSubprocessEnv(homeDir, tmpSubDir)
	noAuthEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)
	fetchEnv := append([]string(nil), noAuthEnv...)

	var askpassPath, tokenPath string
	if strings.TrimSpace(req.InstallToken) != "" {
		askpassPath = filepath.Join(workDir, "askpass.sh")
		tokenPath = filepath.Join(workDir, "token")
		if err := os.WriteFile(tokenPath, []byte(req.InstallToken), 0o600); err != nil {
			cleanup()
			return "", nil, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			cleanup()
			return "", nil, err
		}
		fetchEnv = append(fetchEnv, "GIT_ASKPASS="+askpassPath)
	}
	purge := func() {
		if tokenPath != "" {
			_ = os.Remove(tokenPath)
			tokenPath = ""
		}
		if askpassPath != "" {
			_ = os.Remove(askpassPath)
			askpassPath = ""
		}
	}
	defer purge()

	gitRun := func(env []string, args ...string) error {
		hardened := append([]string{
			"-c", "core.hooksPath=/dev/null",
			"-c", "core.fsmonitor=false",
			"-c", "protocol.file.allow=never",
			"-c", "submodule.recurse=false",
		}, args...)
		cmd := exec.CommandContext(ctx, "git", hardened...)
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = repoDir
		cmd.Env = env
		cmd.Stdout = &proc.CappedBuffer{Limit: 1 << 20}
		cmd.Stderr = &proc.CappedBuffer{Limit: 1 << 20}
		runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
		if timedOut {
			return fmt.Errorf("git %s timed out", args[0])
		}
		return runErr
	}

	if err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		cleanup()
		return "", nil, err
	}
	if err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		cleanup()
		return "", nil, err
	}
	if err := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=50", "origin", req.BaseSHA, req.HeadSHA); err != nil {
		cleanup()
		return "", nil, err
	}
	purge()
	if err := gitRun(noAuthEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		cleanup()
		return "", nil, err
	}
	return repoDir, cleanup, nil
}

func (c *ManviReviewClient) budgetCeiling(req ReviewRequest) int64 {
	if req.MaxSpendNanoUSD > 0 {
		return req.MaxSpendNanoUSD
	}
	if c.MaxSpendNanoUSD > 0 {
		return c.MaxSpendNanoUSD
	}
	return DefaultReviewMaxSpendNanoUSD
}

// ReviewFlex executes a synchronous Bedrock Flex multi-persona PR review.
func (c *ManviReviewClient) ReviewFlex(ctx context.Context, req ReviewRequest) (ReviewOutcome, error) {
	repoDir, cleanup, err := c.cloneForReview(ctx, req)
	if err != nil {
		return ReviewOutcome{}, err
	}
	defer cleanup()

	var res manviPRReviewResult
	err = c.callServe(ctx, manviOpReviewPR, map[string]any{
		"checkout_path": repoDir,
		"base_sha":      req.BaseSHA,
		"head_sha":      req.HeadSHA,
		"repository":    req.Owner + "/" + req.Repo,
		"pull_number":   req.PullNumber,
		"budget_envelope": map[string]any{
			"max_spend_nano_usd": c.budgetCeiling(req),
		},
	}, &res)
	if err != nil {
		return ReviewOutcome{}, err
	}
	return convertManviReviewResult(res), nil
}

// SubmitBatchReview submits an asynchronous Bedrock Batch multi-persona PR review.
func (c *ManviReviewClient) SubmitBatchReview(ctx context.Context, req ReviewRequest) (ReviewSubmitResult, error) {
	repoDir, cleanup, err := c.cloneForReview(ctx, req)
	if err != nil {
		return ReviewSubmitResult{}, err
	}
	defer cleanup()

	var res manviBatchSubmitResult
	err = c.callServe(ctx, manviOpReviewPRBatchSubmit, map[string]any{
		"checkout_path": repoDir,
		"base_sha":      req.BaseSHA,
		"head_sha":      req.HeadSHA,
		"repository":    req.Owner + "/" + req.Repo,
		"pull_number":   req.PullNumber,
		"budget_envelope": map[string]any{
			"max_spend_nano_usd": c.budgetCeiling(req),
		},
	}, &res)
	if err != nil {
		return ReviewSubmitResult{}, err
	}
	return ReviewSubmitResult{
		JobARN:  res.JobARN,
		JobName: res.JobName,
		Status:  res.Status,
	}, nil
}

// PollBatchReview polls a pending Bedrock Batch PR review job via Manvi.
func (c *ManviReviewClient) PollBatchReview(ctx context.Context, jobARN string) (ReviewPollResult, error) {
	var res manviBatchPollResult
	err := c.callServe(ctx, manviOpReviewPRBatchPoll, map[string]any{
		"job_arn": jobARN,
	}, &res)
	if err != nil {
		return ReviewPollResult{}, err
	}
	out := ReviewPollResult{
		JobARN:  res.JobARN,
		Status:  res.Status,
		Done:    res.Done,
		Message: res.Message,
	}
	if res.Done {
		if res.Review != nil {
			conv := convertManviReviewResult(*res.Review)
			if !res.OK {
				conv.OK = false
				conv.Degraded = true
				if conv.DegradedMessage == "" {
					conv.DegradedMessage = fmt.Sprintf("batch review job %s did not complete cleanly", res.Status)
				}
			}
			out.Outcome = &conv
		} else {
			out.Outcome = &ReviewOutcome{
				OK:              false,
				Degraded:        true,
				DegradedMessage: fmt.Sprintf("batch review job %s returned no review result", res.Status),
				InferenceTier:   ReviewTierBatch,
			}
		}
	}
	return out, nil
}

func convertManviReviewResult(res manviPRReviewResult) ReviewOutcome {
	out := ReviewOutcome{
		OK:             res.OK,
		Summary:        res.Summary,
		InferenceTier:  res.Budget.InferenceTier,
		SettledNanoUSD: res.Budget.SettledNanoUSD,
	}
	for _, c := range res.Comments {
		if len(out.Annotations) >= MaxCheckRunAnnotations {
			break
		}
		if c.Path == "" || gitrev.CheckRepoPath(c.Path) != nil {
			continue
		}
		line := c.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		if strings.EqualFold(c.Severity, "blocker") {
			level = "failure"
			out.BlockingCount++
		}
		out.Annotations = append(out.Annotations, CheckRunAnnotation{
			Path:            c.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           "devcouncil/ai-review/" + sanitizeCode(c.Persona),
			Message:         sanitizeAnnotationText(c.Body),
		})
	}
	return out
}
