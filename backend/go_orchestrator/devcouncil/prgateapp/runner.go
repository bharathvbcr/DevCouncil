package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// subprocessWaitDelay bounds how long a child's output pipes may stay open
// after it is killed at the deadline, so a grandchild holding them cannot keep
// the run alive (the group kill reaches it; this bounds the reap).
const subprocessWaitDelay = 5 * time.Second

const (
	// defaultInitialFetchDepth is the initial shallow fetch depth for PR base
	// and head commits, large enough to resolve merge-base in one fetch for
	// typical PRs without downloading full repository history.
	defaultInitialFetchDepth = 50
	// defaultMaxFetchDepth caps the cumulative shallow depth fetched per commit
	// across the initial fetch and all deepen retries.
	defaultMaxFetchDepth = 2000
	// defaultMaxDeepenAttempts caps how many `--deepen` retries Run will make
	// after the initial fetch.
	defaultMaxDeepenAttempts = 8
)

// RunRequest carries the validated PR or merge_group parameters handed to a gate Runner.
type RunRequest struct {
	Owner             string
	Repo              string
	CloneURL          string
	InstallToken      string
	BaseRef           string
	BaseSHA           string
	HeadSHA           string
	PullNumber        int
	EventType         string
	Private           bool
	MergeGroup        bool
	Siblings          []SiblingPR
	InspectedSiblings int
	DedupDegraded     []string
}

// ManviVerifyReport is the privacy-safe verdict produced by external Manvi CLI
// verification for the `devcouncil/verify` Check Run.
type ManviVerifyReport struct {
	Passed    bool   `json:"passed"`
	Degraded  bool   `json:"degraded,omitempty"`
	ErrorCode string `json:"error_code,omitempty"`
	Summary   string `json:"summary,omitempty"`
}

// RunOutcome bundles the PR Gate report with patch-ID / changed-file metadata
// for the collision index and the optional Manvi CLI verification verdict.
type RunOutcome struct {
	Report          prgate.Report
	PatchIDs        []string
	PatchIDDegraded bool
	ChangedFiles    []string
	Verify          *ManviVerifyReport
}

// SuiteResult aggregates all three hosted PR Gate verification stages executed
// against a single ephemeral checkout.
type SuiteResult struct {
	PRGate    prgate.Report
	PRGateErr error
	Verify    VerifyReport
	Dedup     DedupReport
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// DetailedRunner is an optional extension of Runner that also returns canonical
// `git patch-id --stable` hashes, changed file paths, and Manvi CLI verification
// results from the same ephemeral checkout.
type DetailedRunner interface {
	RunDetailed(ctx context.Context, req RunRequest) (RunOutcome, error)
}

// VerifyRunner executes Manvi verification for a commit and returns a
// privacy-safe ManviVerifyReport for the `devcouncil/verify` Check Run.
type VerifyRunner interface {
	Verify(ctx context.Context, req RunRequest) (ManviVerifyReport, error)
}

// InternalReviewSlice is a private, metered review artifact containing budgeted
// diff hunks and call-graph source context produced by `devmap slice-pr`.
//
// Privacy invariant: InternalReviewSlice is strictly for internal metered
// agentic review workers and MUST NEVER be serialized into public
// prgate.Report, GitHub PR comments, SARIF output, or workflow annotations.
type InternalReviewSlice struct {
	Owner      string                `json:"owner"`
	Repo       string                `json:"repo"`
	PullNumber int                   `json:"pull_number"`
	BaseSHA    string                `json:"base_sha"`
	HeadSHA    string                `json:"head_sha"`
	Slice      *devmap.SlicePRResult `json:"-"`
}

// ReviewSliceRunner produces an InternalReviewSlice for metered review workers,
// keeping source-bearing slices separate from public deterministic prgate
// reports.
type ReviewSliceRunner interface {
	RunReviewSlice(ctx context.Context, req RunRequest, opts devmap.SlicePROptions) (InternalReviewSlice, error)
}

// SuiteRunner executes the full hosted verification suite (`devcouncil/pr-gate`,
// `devcouncil/verify`, and `devcouncil/pr-dedup`) against one ephemeral checkout.
type SuiteRunner interface {
	Runner
	RunSuite(ctx context.Context, req RunRequest) (SuiteResult, error)
}

// CLIRunner shallow-clones the PR head, base, and bounded overlapping sibling
// commits into an ephemeral temporary directory (treating the checkout strictly
// as untrusted data) and runs `devcouncil pr-gate`, Manvi `dcverify` / `manvi`,
// and local `git patch-id` / `git merge-tree` deduplication.
type CLIRunner struct {
	DevCouncilBin     string
	DevMapBin         string
	DCVerifyBin       string
	DCRedactBin       string
	ManviBin          string
	BuildIndex        bool
	Timeout           time.Duration
	InitialFetchDepth int
	MaxFetchDepth     int
	MaxDeepenAttempts int
}

type ephemeralCheckout struct {
	workDir      string
	repoDir      string
	baseEnv      []string
	noAuthGitEnv []string
	// fetchedSiblings are the overlapping sibling PR heads fetched while
	// credentials were still present; dedupDegraded names the ones skipped.
	fetchedSiblings []SiblingPR
	dedupDegraded   []string
}

func (c *ephemeralCheckout) cleanup() {
	if c != nil && c.workDir != "" {
		_ = os.RemoveAll(c.workDir)
	}
}

func (r *CLIRunner) prepareCheckout(runCtx context.Context, req RunRequest) (*ephemeralCheckout, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return nil, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return nil, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return nil, errors.New("refusing non-HTTPS repository clone URL")
	}

	workDir, err := os.MkdirTemp("", "devcouncil-app-run-*")
	if err != nil {
		return nil, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	cleanupOnErr := true
	defer func() {
		if cleanupOnErr {
			_ = os.RemoveAll(workDir)
		}
	}()

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return nil, err
		}
	}

	// Build strict allowlist environment — never passes DEVCOUNCIL_WEBHOOK_SECRET,
	// DEVCOUNCIL_RELAY_TOKEN, private key paths, or ambient host credentials.
	baseEnv := allowlistedSubprocessEnv(homeDir, tmpSubDir)

	fetchEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	var askpassPath, tokenPath string
	if strings.TrimSpace(req.InstallToken) != "" {
		askpassPath = filepath.Join(workDir, "askpass.sh")
		tokenPath = filepath.Join(workDir, "token")
		if err := os.WriteFile(tokenPath, []byte(req.InstallToken), 0o600); err != nil {
			return nil, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return nil, err
		}
		fetchEnv = append(fetchEnv, "GIT_ASKPASS="+askpassPath)
	}
	purgeAuthFiles := func() {
		if tokenPath != "" {
			_ = os.Remove(tokenPath)
			tokenPath = ""
		}
		if askpassPath != "" {
			_ = os.Remove(askpassPath)
			askpassPath = ""
		}
	}
	defer purgeAuthFiles()

	gitRun := func(env []string, args ...string) (string, error) {
		hardened := append([]string{
			"-c", "core.hooksPath=/dev/null",
			"-c", "core.fsmonitor=false",
			"-c", "protocol.file.allow=never",
			"-c", "submodule.recurse=false",
		}, args...)
		cmd := exec.CommandContext(runCtx, "git", hardened...)
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = repoDir
		cmd.Env = env
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return "", fmt.Errorf("git %s did not finish within the run's deadline", args[0])
		}
		if err != nil {
			return "", fmt.Errorf("git %s failed: %w", args[0], err)
		}
		return strings.TrimSpace(stdout.String()), nil
	}

	initialDepth := r.InitialFetchDepth
	if initialDepth <= 0 {
		initialDepth = defaultInitialFetchDepth
	}
	maxDepth := r.MaxFetchDepth
	if maxDepth <= 0 {
		maxDepth = defaultMaxFetchDepth
	}
	if maxDepth < initialDepth {
		maxDepth = initialDepth
	}
	maxDeepenAttempts := r.MaxDeepenAttempts
	if maxDeepenAttempts <= 0 {
		maxDeepenAttempts = defaultMaxDeepenAttempts
	}

	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return nil, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return nil, err
	}
	// Avoid --filter=blob:none: partial clones configure a promisor remote that
	// triggers lazy network fetches during checkout and `devcouncil pr-gate`,
	// breaking private repositories after purgeAuthFiles() deletes the token.
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return nil, err
	}

	// Fetch a bounded set of overlapping sibling PR head SHAs while fetchEnv
	// still holds credentials; purge immediately afterward.
	dedupDegraded := append([]string(nil), req.DedupDegraded...)
	var fetchedSiblings []SiblingPR
	for _, sib := range req.Siblings {
		if len(fetchedSiblings) >= MaxSiblingFetches {
			break
		}
		if !gitrev.IsSHA40(sib.HeadSHA) {
			dedupDegraded = append(dedupDegraded, fmt.Sprintf("invalid_sibling_sha_pr_%d", sib.Number))
			continue
		}
		if _, err := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=1", "origin", sib.HeadSHA); err != nil {
			dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_fetch_failed_pr_%d", sib.Number))
			continue
		}
		fetchedSiblings = append(fetchedSiblings, sib)
	}

	shallowPath := filepath.Join(repoDir, ".git", "shallow")
	fetchedDepth := initialDepth
	deepenStep := initialDepth
	for attempt := 0; ; attempt++ {
		mb, mbErr := gitRun(noAuthGitEnv, "merge-base", req.BaseSHA, req.HeadSHA)
		if mbErr == nil && gitrev.IsSHA40(mb) {
			break
		}
		if runCtx.Err() != nil {
			if mbErr != nil {
				return nil, mbErr
			}
			return nil, runCtx.Err()
		}
		if _, statErr := os.Stat(shallowPath); statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if mbErr != nil {
					return nil, fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", mbErr)
				}
				return nil, fmt.Errorf("git merge-base returned invalid commit SHA %q after fetching full reachable history", mb)
			}
			return nil, fmt.Errorf("stat shallow marker: %w", statErr)
		}
		if attempt >= maxDeepenAttempts || fetchedDepth >= maxDepth {
			if mbErr != nil {
				return nil, fmt.Errorf("git merge-base did not resolve within shallow fetch depth limit (%d): %w", fetchedDepth, mbErr)
			}
			return nil, fmt.Errorf("git merge-base returned invalid commit SHA %q within shallow fetch depth limit (%d)", mb, fetchedDepth)
		}
		step := deepenStep
		if remaining := maxDepth - fetchedDepth; step > remaining {
			step = remaining
		}
		if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin", req.BaseSHA, req.HeadSHA); err != nil {
			return nil, err
		}
		fetchedDepth += step
		deepenStep *= 2
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `git merge-tree`, `dcverify`, `devmap`,
	// `manvi`, or `devcouncil pr-gate`.
	purgeAuthFiles()

	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return nil, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return nil, err
	}
	if actualHead != req.HeadSHA {
		return nil, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", actualHead, req.HeadSHA)
	}

	cleanupOnErr = false
	return &ephemeralCheckout{
		workDir:         workDir,
		repoDir:         repoDir,
		baseEnv:         baseEnv,
		noAuthGitEnv:    noAuthGitEnv,
		fetchedSiblings: fetchedSiblings,
		dedupDegraded:   dedupDegraded,
	}, nil
}

// Run executes `devcouncil pr-gate` (via RunSuite) and returns its report.
func (r *CLIRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	res, err := r.RunSuite(ctx, req)
	if err != nil {
		return prgate.Report{}, err
	}
	if res.PRGateErr != nil {
		return prgate.Report{}, res.PRGateErr
	}
	return res.PRGate, nil
}

// RunSuite performs an ephemeral shallow fetch of base, head, and bounded
// overlapping sibling commits — deepening in bounded exponential steps until
// `git merge-base` succeeds — with hooks, fsmonitor, global/system gitconfig,
// and file:// protocol disabled, strict allowlisted subprocess environment, and
// credentials deleted immediately after the fetch loop before `git checkout`,
// `git merge-tree`, `dcverify`, or `devcouncil pr-gate` runs.
func (r *CLIRunner) RunSuite(ctx context.Context, req RunRequest) (SuiteResult, error) {
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return SuiteResult{}, errors.New("devcouncil binary path is not configured")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return SuiteResult{}, err
	}
	defer checkout.cleanup()

	// Ensure all pinned tool binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin, r.ManviBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(checkout.repoDir, bin); err != nil {
			return SuiteResult{}, err
		}
	}

	// Stage 1: Local pre-CI PR deduplication & 3-way merge-tree collision check.
	inspectedCount := req.InspectedSiblings
	if inspectedCount < len(req.Siblings) {
		inspectedCount = len(req.Siblings)
	}
	dedupReport := runLocalDedup(
		runCtx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		req.BaseSHA,
		req.HeadSHA,
		req.BaseRef,
		checkout.fetchedSiblings,
		inspectedCount,
		checkout.dedupDegraded,
	)

	// Stage 2: Deterministic Manvi verification (`dcverify` + range/policy gates).
	verifyReport := runManviVerifyStage(runCtx, checkout.repoDir, req.BaseSHA, req.HeadSHA, r.DCVerifyBin)

	// Stage 3: Existing `devcouncil pr-gate` static analysis + DevMap blast.
	jsonOut := filepath.Join(checkout.workDir, "pr-gate.json")
	args := []string{
		"pr-gate",
		"--repo", checkout.repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--mode", "enforce",
		"--format", "json",
		"--json-out", jsonOut,
		fmt.Sprintf("--build-index=%t", r.BuildIndex),
		"--timeout", timeout.String(),
	}
	if r.DevMapBin != "" {
		args = append(args, "--devmap", r.DevMapBin)
	}
	if r.DCVerifyBin != "" {
		args = append(args, "--dcverify", r.DCVerifyBin)
	}
	if r.DCRedactBin != "" {
		args = append(args, "--dcredact", r.DCRedactBin)
	}

	cmd := exec.CommandContext(runCtx, r.DevCouncilBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = checkout.workDir
	cmd.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)

	result := SuiteResult{
		Verify: verifyReport,
		Dedup:  dedupReport,
	}
	// A run cut off at its deadline is not a verdict, whatever it left in
	// --json-out: the report may be one the killed process was still writing.
	if timedOut {
		result.PRGateErr = fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
		return result, nil
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			result.PRGateErr = fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		} else {
			result.PRGateErr = fmt.Errorf("read pr-gate report: %w", readErr)
		}
		return result, nil
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		result.PRGateErr = fmt.Errorf("decode pr-gate report: %w", err)
		return result, nil
	}
	result.PRGate = report
	return result, nil
}

// RunDetailed performs an ephemeral credential-purged checkout and runs
// `devcouncil pr-gate`, canonical `git patch-id --stable` extraction, and
// optional external `manvi verify` execution for the stateful collision index.
func (r *CLIRunner) RunDetailed(ctx context.Context, req RunRequest) (RunOutcome, error) {
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return RunOutcome{}, errors.New("devcouncil binary path is not configured")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return RunOutcome{}, err
	}
	defer checkout.cleanup()

	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin, r.ManviBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(checkout.repoDir, bin); err != nil {
			return RunOutcome{}, err
		}
	}

	changedFiles := extractChangedFiles(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	patchIDs, patchIDErr := extractStablePatchIDs(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA)

	jsonOut := filepath.Join(checkout.workDir, "pr-gate.json")
	args := []string{
		"pr-gate",
		"--repo", checkout.repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--mode", "enforce",
		"--format", "json",
		"--json-out", jsonOut,
		fmt.Sprintf("--build-index=%t", r.BuildIndex),
		"--timeout", timeout.String(),
	}
	if r.DevMapBin != "" {
		args = append(args, "--devmap", r.DevMapBin)
	}
	if r.DCVerifyBin != "" {
		args = append(args, "--dcverify", r.DCVerifyBin)
	}
	if r.DCRedactBin != "" {
		args = append(args, "--dcredact", r.DCRedactBin)
	}

	cmd := exec.CommandContext(runCtx, r.DevCouncilBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = checkout.workDir
	cmd.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return RunOutcome{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return RunOutcome{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return RunOutcome{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return RunOutcome{}, fmt.Errorf("decode pr-gate report: %w", err)
	}

	var verifyRes *ManviVerifyReport
	if strings.TrimSpace(r.ManviBin) != "" {
		vr := runManviVerify(runCtx, r.ManviBin, checkout.repoDir, checkout.workDir, checkout.baseEnv, req.BaseSHA, req.HeadSHA, timeout)
		verifyRes = &vr
	}

	return RunOutcome{
		Report:          report,
		PatchIDs:        patchIDs,
		PatchIDDegraded: patchIDErr != nil,
		ChangedFiles:    changedFiles,
		Verify:          verifyRes,
	}, nil
}

const (
	maxPatchDiffBytes    = 32 << 20 // 32 MiB streaming cap for git patch-id
	maxVerifyOutputBytes = 1 << 20  // 1 MiB cap for manvi verify stdout/stderr
)

func extractChangedFiles(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) []string {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return nil
	}
	cmd := exec.CommandContext(ctx, "git",
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"diff", "--name-only", baseSHA, headSHA,
	)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
	stdout := &proc.CappedBuffer{Limit: maxVerifyOutputBytes}
	cmd.Stdout = stdout
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut || err != nil || stdout.Overflowed() {
		return nil
	}
	out := strings.TrimSpace(stdout.String())
	if out == "" {
		return nil
	}
	var paths []string
	for _, line := range strings.Split(out, "\n") {
		if trimmed := strings.TrimSpace(line); trimmed != "" {
			paths = append(paths, trimmed)
		}
	}
	return sanitizeIndexPaths(paths)
}

func extractStablePatchIDs(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return nil, errors.New("invalid base or head commit SHA")
	}
	newIsolatedGitCmd := func(args ...string) *exec.Cmd {
		cmd := exec.CommandContext(ctx, "git", args...)
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = repoDir
		cmd.Env = env
		return cmd
	}
	diffCmd := newIsolatedGitCmd(
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
		"diff", "--no-ext-diff", "--binary", baseSHA, headSHA,
	)
	diffPipe, err := diffCmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("open git diff pipe: %w", err)
	}

	pidCmd := newIsolatedGitCmd(
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"patch-id", "--stable",
	)
	limitedReader := &io.LimitedReader{R: diffPipe, N: maxPatchDiffBytes + 1}
	pidCmd.Stdin = limitedReader
	pidOut := &proc.CappedBuffer{Limit: maxVerifyOutputBytes}
	pidCmd.Stdout = pidOut

	if err := diffCmd.Start(); err != nil {
		return nil, fmt.Errorf("start git diff: %w", err)
	}
	if err := pidCmd.Start(); err != nil {
		_ = diffCmd.Process.Kill()
		_, _ = proc.RunBounded(ctx, diffCmd.Wait)
		return nil, fmt.Errorf("start git patch-id: %w", err)
	}

	pidErr, pidTimedOut := proc.RunBounded(ctx, pidCmd.Wait)
	// Drain/close diff pipe if limitedReader stopped early so diffCmd can exit.
	if limitedReader.N == 0 {
		_ = diffPipe.Close()
	}
	diffErr, diffTimedOut := proc.RunBounded(ctx, diffCmd.Wait)
	if limitedReader.N == 0 {
		return nil, errors.New("git diff exceeded maximum patch-id streaming size")
	}
	if diffTimedOut || pidTimedOut {
		return nil, errors.New("git patch-id extraction timed out")
	}
	if diffErr != nil {
		return nil, fmt.Errorf("git diff failed: %w", diffErr)
	}
	if pidErr != nil {
		return nil, fmt.Errorf("git patch-id failed: %w", pidErr)
	}
	if pidOut.Overflowed() {
		return nil, errors.New("git patch-id output exceeded maximum allowed size")
	}

	var ids []string
	for _, line := range strings.Split(strings.TrimSpace(pidOut.String()), "\n") {
		fields := strings.Fields(line)
		if len(fields) > 0 && fields[0] != "" {
			ids = append(ids, fields[0])
		}
	}
	return sanitizeHexHashes(ids), nil
}

func resolvePinnedBinary(repoDir, bin string) (string, error) {
	trimmed := strings.TrimSpace(bin)
	if trimmed == "" || hasControlChar(trimmed) {
		return "", errors.New("binary path is empty or contains control characters")
	}
	resolved := trimmed
	if !filepath.IsAbs(resolved) {
		found, err := exec.LookPath(resolved)
		if err != nil {
			return "", fmt.Errorf("locate binary %q: %w", trimmed, err)
		}
		resolved = found
	}
	absPath, err := filepath.Abs(resolved)
	if err != nil {
		return "", fmt.Errorf("resolve binary path %q: %w", trimmed, err)
	}
	if evalPath, err := filepath.EvalSymlinks(absPath); err == nil {
		absPath = evalPath
	}
	info, err := os.Stat(absPath)
	if err != nil {
		return "", fmt.Errorf("stat binary %q: %w", trimmed, err)
	}
	if !info.Mode().IsRegular() {
		return "", fmt.Errorf("binary %q is not a regular file", trimmed)
	}
	if err := ensurePathOutside(repoDir, absPath); err != nil {
		return "", err
	}
	return absPath, nil
}

func runManviVerify(ctx context.Context, manviBin, repoDir, workDir string, baseEnv []string, baseSHA, headSHA string, timeout time.Duration) ManviVerifyReport {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return ManviVerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_invalid_sha",
			Summary:   "Manvi verification rejected invalid commit SHA; failing closed.",
		}
	}
	resolvedBin, err := resolvePinnedBinary(repoDir, manviBin)
	if err != nil {
		return ManviVerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_invalid_binary",
			Summary:   "Manvi verification binary failed validation; failing closed.",
		}
	}
	// #nosec G204 -- resolvedBin is verified via resolvePinnedBinary as an existing regular file strictly outside repoDir; baseSHA/headSHA are validated 40-hex SHAs.
	cmd := exec.CommandContext(ctx, resolvedBin,
		"verify",
		"--repo", repoDir,
		"--base", baseSHA,
		"--head", headSHA,
		"--json",
	)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = workDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	stdout := &proc.CappedBuffer{Limit: maxVerifyOutputBytes}
	stderr := &proc.CappedBuffer{Limit: maxVerifyOutputBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return ManviVerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_timeout",
			Summary:   fmt.Sprintf("Manvi verification did not finish within %s; failing closed.", timeout),
		}
	}
	if stdout.Overflowed() {
		return ManviVerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_output_overflow",
			Summary:   "Manvi verification output exceeded maximum allowed size; failing closed.",
		}
	}
	var parsed struct {
		Passed    *bool  `json:"passed"`
		Degraded  bool   `json:"degraded"`
		Status    string `json:"status"`
		ErrorCode string `json:"error_code"`
		Summary   string `json:"summary"`
	}
	rawOut := bytes.TrimSpace(stdout.Bytes())
	if len(rawOut) > 0 && json.Unmarshal(rawOut, &parsed) == nil && (parsed.Passed != nil || parsed.Status != "") {
		passed := false
		if parsed.Passed != nil {
			passed = *parsed.Passed
		} else {
			passed = strings.EqualFold(parsed.Status, "passed") || strings.EqualFold(parsed.Status, "verified")
		}
		degraded := parsed.Degraded || strings.EqualFold(parsed.Status, "degraded") || strings.EqualFold(parsed.Status, "error")
		if degraded {
			passed = false
		}
		summary := sanitizeAnnotationText(parsed.Summary)
		if summary == "" {
			if passed {
				summary = "Manvi verification passed."
			} else if degraded {
				summary = "Manvi verification degraded; failing closed."
			} else {
				summary = "Manvi verification reported blocking findings."
			}
		}
		return ManviVerifyReport{
			Passed:    passed && runErr == nil,
			Degraded:  degraded,
			ErrorCode: sanitizeCode(parsed.ErrorCode),
			Summary:   summary,
		}
	}
	if runErr != nil {
		return ManviVerifyReport{
			Passed:    false,
			Degraded:  true,
			ErrorCode: "manvi_verify_failed",
			Summary:   "Manvi verification failed to complete cleanly; failing closed.",
		}
	}
	return ManviVerifyReport{
		Passed:    false,
		Degraded:  true,
		ErrorCode: "manvi_verify_invalid_output",
		Summary:   "Manvi verification produced missing or invalid JSON output; failing closed.",
	}
}

// RunReviewSlice produces an InternalReviewSlice for metered agentic review
// workers using the pinned external `devmap` binary against an ephemeral
// hardened checkout. Base-tier public PR Gate reports are never populated from
// this artifact.
func (r *CLIRunner) RunReviewSlice(ctx context.Context, req RunRequest, opts devmap.SlicePROptions) (InternalReviewSlice, error) {
	if strings.TrimSpace(r.DevMapBin) == "" {
		return InternalReviewSlice{}, errors.New("devmap binary path is not configured")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return InternalReviewSlice{}, err
	}
	defer checkout.cleanup()

	if err := ensurePathOutside(checkout.repoDir, r.DevMapBin); err != nil {
		return InternalReviewSlice{}, err
	}

	client := devmap.New(r.DevMapBin, checkout.repoDir)
	client.Timeout = timeout
	client.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")

	needBuild := r.BuildIndex
	if !needBuild {
		if st, err := client.Status(runCtx); err != nil || !st.QueryReady {
			needBuild = true
		}
	}
	if needBuild {
		if _, err := client.Build(runCtx, timeout); err != nil {
			return InternalReviewSlice{}, fmt.Errorf("build devmap index for review slice: %w", err)
		}
	}

	if strings.TrimSpace(opts.Since) == "" {
		opts.Since = req.BaseSHA
	}
	opts.ExpectedHeadSHA = req.HeadSHA

	slice, err := client.SlicePR(runCtx, opts)
	if err != nil {
		return InternalReviewSlice{}, err
	}

	return InternalReviewSlice{
		Owner:      req.Owner,
		Repo:       req.Repo,
		PullNumber: req.PullNumber,
		BaseSHA:    req.BaseSHA,
		HeadSHA:    req.HeadSHA,
		Slice:      slice,
	}, nil
}

// allowlistedSubprocessEnv constructs a minimal, strict allowlist environment
// for git and `devcouncil pr-gate` children running against untrusted repos.
func allowlistedSubprocessEnv(homeDir, tmpDir string) []string {
	env := []string{
		"HOME=" + homeDir,
		"TMPDIR=" + tmpDir,
	}
	for _, key := range []string{"PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ"} {
		if v := os.Getenv(key); v != "" {
			env = append(env, key+"="+v)
		}
	}
	return env
}

func ensurePathOutside(root, candidate string) error {
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		resolvedRoot = filepath.Clean(root)
	}
	resolvedCand, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		resolvedCand = filepath.Clean(candidate)
	}
	rel, err := filepath.Rel(resolvedRoot, resolvedCand)
	if err != nil {
		return nil
	}
	if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
		return fmt.Errorf("refusing binary %q inside untrusted repository checkout", candidate)
	}
	return nil
}
