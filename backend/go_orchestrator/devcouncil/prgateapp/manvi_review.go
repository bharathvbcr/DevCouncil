package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// ManviReviewOptions configures a unified `manvi review --json` run invoked by
// DevCouncil's prgateapp worker against an ephemeral hardened checkout.
type ManviReviewOptions struct {
	Title            string
	Description      string
	TaskID           string
	StoreDB          string
	CoveragePath     string
	RunAffectedTests bool
	RequiredChecks   []string // NAME=COMMAND entries forwarded to --required-check
	RubricPath       string
	RubricSHA256     string
	MaxSpendNanoUSD  int64
	LedgerPath       string
	AllowEgress      bool
	// ExtraEnv supplies non-GitHub operator environment variables (for example
	// LLM provider settings) to the manvi child. GitHub tokens and webhook
	// secrets are always stripped.
	ExtraEnv []string
}

// ManviReviewVerdict mirrors Manvi's PRReviewVerdict wire payload.
type ManviReviewVerdict struct {
	Recommendation string   `json:"recommendation"`
	DecidedBy      []string `json:"decided_by,omitempty"`
}

// ManviReviewResult is the decoded JSON output of `manvi review --json`.
type ManviReviewResult struct {
	OK            bool                `json:"ok"`
	Summary       string              `json:"summary"`
	Verdict       *ManviReviewVerdict `json:"verdict,omitempty"`
	SessionIDs    []string            `json:"session_ids,omitempty"`
	LeaseID       string              `json:"lease_id,omitempty"`
	StoreReviewID int64               `json:"store_review_id,omitempty"`
	ReviewRecord  dc.ReviewRecord     `json:"review_record"`
	ExitCode      int                 `json:"-"`
	RawJSON       json.RawMessage     `json:"-"`
}

// ManviReviewRunner executes the unified Manvi PR review agent against a PR.
type ManviReviewRunner interface {
	RunManviReview(ctx context.Context, req RunRequest, opts ManviReviewOptions) (ManviReviewResult, error)
}

// RunManviReview prepares a hardened ephemeral checkout (purging GitHub fetch
// credentials before analysis) and invokes the pinned external `manvi review`
// binary so prgateapp shares the same review engine as CLI, `manvi serve`, and
// GitHub Actions.
func (r *CLIRunner) RunManviReview(ctx context.Context, req RunRequest, opts ManviReviewOptions) (ManviReviewResult, error) {
	if strings.TrimSpace(r.ManviBin) == "" {
		return ManviReviewResult{}, errors.New("manvi binary path is not configured")
	}
	if !opts.AllowEgress {
		return ManviReviewResult{}, errors.New("manvi PR review requires explicit AllowEgress consent")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 10 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return ManviReviewResult{}, err
	}
	defer checkout.cleanup()

	return r.runManviReviewInCheckout(runCtx, checkout, req, opts)
}

func (r *CLIRunner) runManviReviewInCheckout(ctx context.Context, checkout *ephemeralCheckout, req RunRequest, opts ManviReviewOptions) (ManviReviewResult, error) {
	if strings.TrimSpace(r.ManviBin) == "" {
		return ManviReviewResult{}, errors.New("manvi binary path is not configured")
	}
	for _, bin := range []string{
		r.ManviBin,
		r.DevMapBin,
		r.DCVerifyBin,
		r.DCRedactBin,
		r.DCGrepBin,
		r.DCStoreBin,
	} {
		if strings.TrimSpace(bin) == "" {
			continue
		}
		if err := ensurePathOutside(checkout.repoDir, bin); err != nil {
			return ManviReviewResult{}, err
		}
	}

	args := []string{
		"review",
		"--checkout", checkout.repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--allow-egress",
		"--json",
	}
	if req.Owner != "" && req.Repo != "" {
		args = append(args, "--repo", req.Owner+"/"+req.Repo)
	}
	if req.PullNumber > 0 {
		args = append(args, "--pr", strconv.Itoa(req.PullNumber))
	}
	if strings.TrimSpace(opts.Title) != "" {
		args = append(args, "--title", opts.Title)
	}
	if strings.TrimSpace(opts.Description) != "" {
		args = append(args, "--description", opts.Description)
	}
	if strings.TrimSpace(opts.TaskID) != "" {
		args = append(args, "--task", strings.TrimSpace(opts.TaskID))
	}
	if strings.TrimSpace(opts.StoreDB) != "" {
		args = append(args, "--store-db", strings.TrimSpace(opts.StoreDB))
	}
	if strings.TrimSpace(opts.CoveragePath) != "" {
		args = append(args, "--coverage", strings.TrimSpace(opts.CoveragePath))
	}
	if opts.RunAffectedTests {
		args = append(args, "--affected-tests")
	}
	for _, chk := range opts.RequiredChecks {
		if strings.TrimSpace(chk) != "" {
			args = append(args, "--required-check", strings.TrimSpace(chk))
		}
	}
	if strings.TrimSpace(opts.RubricPath) != "" {
		args = append(args, "--rubric", strings.TrimSpace(opts.RubricPath))
	}
	if strings.TrimSpace(opts.RubricSHA256) != "" {
		args = append(args, "--rubric-sha256", strings.TrimSpace(opts.RubricSHA256))
	}
	if opts.MaxSpendNanoUSD > 0 {
		args = append(args, "--max-spend-nano-usd", strconv.FormatInt(opts.MaxSpendNanoUSD, 10))
	}
	if strings.TrimSpace(opts.LedgerPath) != "" {
		args = append(args, "--ledger", strings.TrimSpace(opts.LedgerPath))
	}

	env := buildManviReviewChildEnv(checkout.baseEnv, r, opts.ExtraEnv)

	cmd := exec.CommandContext(ctx, r.ManviBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = checkout.workDir
	cmd.Env = env

	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return ManviReviewResult{}, errors.New("manvi review did not finish within the run's deadline")
	}

	exitCode := 0
	if runErr != nil {
		var ee *exec.ExitError
		if errors.As(runErr, &ee) {
			exitCode = ee.ExitCode()
		} else {
			return ManviReviewResult{}, fmt.Errorf("run manvi review: %w", runErr)
		}
	}
	// manvi review exits 0 (no_concerns_found), 10 (changes_required), or
	// 11 (needs_review / unrun checks). Any other exit code is a hard failure.
	if exitCode != 0 && exitCode != 10 && exitCode != 11 {
		msg := strings.TrimSpace(stderr.String())
		if msg == "" {
			msg = runErr.Error()
		}
		return ManviReviewResult{}, fmt.Errorf("manvi review failed (exit %d): %s", exitCode, msg)
	}

	raw := bytes.TrimSpace(stdout.Bytes())
	if len(raw) == 0 {
		return ManviReviewResult{}, fmt.Errorf("manvi review exited %d with empty JSON output", exitCode)
	}
	var res ManviReviewResult
	if err := json.Unmarshal(raw, &res); err != nil {
		return ManviReviewResult{}, fmt.Errorf("decode manvi review JSON output: %w", err)
	}
	res.ExitCode = exitCode
	res.RawJSON = append(json.RawMessage(nil), raw...)
	return res, nil
}

func buildManviReviewChildEnv(baseEnv []string, r *CLIRunner, extraEnv []string) []string {
	blocked := map[string]struct{}{
		"GITHUB_TOKEN":              {},
		"GH_TOKEN":                  {},
		"GIT_ASKPASS":               {},
		"DEVCOUNCIL_WEBHOOK_SECRET": {},
		"DEVCOUNCIL_RELAY_TOKEN":    {},
		"GITHUB_PRIVATE_KEY":        {},
		"GITHUB_APP_PRIVATE_KEY":    {},
	}
	env := make([]string, 0, len(baseEnv)+len(extraEnv)+6)
	for _, entry := range baseEnv {
		if k, _, ok := strings.Cut(entry, "="); ok {
			if _, drop := blocked[strings.ToUpper(k)]; drop {
				continue
			}
		}
		env = append(env, entry)
	}
	env = append(env, "MANVI_PR_REVIEW_ALLOW_EGRESS=1")
	if strings.TrimSpace(r.DevMapBin) != "" {
		env = append(env, "MANVI_MAP_BINARY="+strings.TrimSpace(r.DevMapBin))
	}
	if strings.TrimSpace(r.DCVerifyBin) != "" {
		env = append(env, "MANVI_VERIFY_BINARY="+strings.TrimSpace(r.DCVerifyBin))
	}
	if strings.TrimSpace(r.DCRedactBin) != "" {
		env = append(env, "MANVI_REDACT_BINARY="+strings.TrimSpace(r.DCRedactBin))
	}
	if strings.TrimSpace(r.DCGrepBin) != "" {
		env = append(env, "MANVI_GREP_BINARY="+strings.TrimSpace(r.DCGrepBin))
	}
	if strings.TrimSpace(r.DCStoreBin) != "" {
		env = append(env, "MANVI_STORE_BINARY="+strings.TrimSpace(r.DCStoreBin))
	}
	for _, entry := range extraEnv {
		k, _, ok := strings.Cut(entry, "=")
		if !ok {
			continue
		}
		if _, drop := blocked[strings.ToUpper(strings.TrimSpace(k))]; drop {
			continue
		}
		env = append(env, entry)
	}
	return env
}
