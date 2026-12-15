package prgateapp

import (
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
	Siblings          []SiblingPR
	InspectedSiblings int
	DedupDegraded     []string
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
// as untrusted data) and runs `devcouncil pr-gate`, Manvi `dcverify`, and
// local `git patch-id` / `git merge-tree` deduplication.
type CLIRunner struct {
	DevCouncilBin     string
	DevMapBin         string
	DCVerifyBin       string
	DCRedactBin       string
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
	// or `devcouncil pr-gate`.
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
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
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

// AutoFixRequest carries the validated same-repository PR parameters and
// authorized budget envelope handed to an AutoFixRunner.
type AutoFixRequest struct {
	Owner                    string
	Repo                     string
	CloneURL                 string
	WriteToken               string
	BaseSHA                  string
	HeadSHA                  string
	HeadRef                  string
	PullNumber               int
	Private                  bool
	ReservationID            string
	AuthorizedUSDCeilingNano uint64
	BudgetEnvelope           string
}

// AutoFixResult summarizes the outcome of a branch-pinned Manvi auto-fix run.
type AutoFixResult struct {
	FixCommitSHA    string `json:"fix_commit_sha,omitempty"`
	ActualSpendNano uint64 `json:"actual_spend_nano"`
	BudgetExhausted bool   `json:"budget_exhausted,omitempty"`
	Pushed          bool   `json:"pushed,omitempty"`
	Summary         string `json:"summary,omitempty"`
}

// AutoFixRunner executes a metered, branch-pinned Manvi auto-fix against a
// same-repository pull request, verifies the resulting diff, and pushes one
// verified commit strictly to `refs/heads/<HeadRef>`.
type AutoFixRunner interface {
	RunAutoFix(ctx context.Context, req AutoFixRequest) (AutoFixResult, error)
}

// CLIAutoFixRunner checks out `refs/heads/<HeadRef>`, invokes a pinned Manvi
// binary with a signed `WAYLODE_BUDGET_ENVELOPE` and `WAYLODE_ALLOWED_PUSH_BRANCH`,
// verifies the diff with `devcouncil pr-gate` (when configured), and pushes
// using a short-lived askpass helper scoped strictly to `refs/heads/<HeadRef>`.
type CLIAutoFixRunner struct {
	ManviBin      string
	DevCouncilBin string
	DevMapBin     string
	DCVerifyBin   string
	DCRedactBin   string
	Timeout       time.Duration
}

// ValidateHeadBranchRef verifies that ref is a safe, plain git branch name
// suitable for pinning `refs/heads/<ref>` without refspec injection.
func ValidateHeadBranchRef(ref string) (string, error) {
	branch := strings.TrimSpace(ref)
	if branch == "" || len(branch) > 200 {
		return "", errors.New("head branch ref is empty or too long")
	}
	if strings.HasPrefix(branch, "-") || strings.HasPrefix(branch, "/") || strings.HasSuffix(branch, "/") || strings.HasSuffix(branch, ".") || strings.HasSuffix(branch, ".lock") {
		return "", fmt.Errorf("invalid head branch ref %q", branch)
	}
	if strings.HasPrefix(branch, "refs/") || strings.Contains(branch, "..") || strings.Contains(branch, "@{") || strings.Contains(branch, "//") {
		return "", fmt.Errorf("invalid head branch ref %q", branch)
	}
	if strings.ContainsAny(branch, " \t\r\n\x00~^:?*[\\") {
		return "", fmt.Errorf("head branch ref %q contains forbidden characters", branch)
	}
	return branch, nil
}

// RunAutoFix executes the isolated branch-pinned auto-fix workflow.
func (r *CLIAutoFixRunner) RunAutoFix(ctx context.Context, req AutoFixRequest) (AutoFixResult, error) {
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(req.HeadSHA) {
		return AutoFixResult{}, errors.New("invalid base or head commit SHA")
	}
	headRef, err := ValidateHeadBranchRef(req.HeadRef)
	if err != nil {
		return AutoFixResult{}, err
	}
	if strings.TrimSpace(r.ManviBin) == "" {
		return AutoFixResult{}, errors.New("manvi binary path is not configured")
	}
	if strings.TrimSpace(req.CloneURL) == "" {
		return AutoFixResult{}, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(req.CloneURL, "https://") && !isLoopbackHTTP(req.CloneURL) {
		return AutoFixResult{}, errors.New("refusing non-HTTPS repository clone URL")
	}
	if strings.TrimSpace(req.WriteToken) == "" {
		return AutoFixResult{}, errors.New("auto-fix write token is empty")
	}
	if req.AuthorizedUSDCeilingNano == 0 {
		return AutoFixResult{}, errors.New("auto-fix authorized USD ceiling must be positive")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	workDir, err := os.MkdirTemp("", "devcouncil-autofix-run-*")
	if err != nil {
		return AutoFixResult{}, fmt.Errorf("create ephemeral autofix workdir: %w", err)
	}
	defer os.RemoveAll(workDir)

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return AutoFixResult{}, err
		}
	}

	baseEnv := allowlistedSubprocessEnv(homeDir, tmpSubDir)
	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	makeAskpassEnv := func(prefix, token string) ([]string, func(), error) {
		askpassPath := filepath.Join(workDir, prefix+"-askpass.sh")
		tokenPath := filepath.Join(workDir, prefix+"-token")
		if err := os.WriteFile(tokenPath, []byte(token), 0o600); err != nil {
			return nil, nil, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return nil, nil, err
		}
		cleanup := func() {
			_ = os.Remove(tokenPath)
			_ = os.Remove(askpassPath)
		}
		env := append(append([]string(nil), noAuthGitEnv...), "GIT_ASKPASS="+askpassPath)
		return env, cleanup, nil
	}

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
		runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return "", fmt.Errorf("git %s did not finish within the run's deadline", args[0])
		}
		if runErr != nil {
			return "", fmt.Errorf("git %s failed: %w", args[0], runErr)
		}
		return strings.TrimSpace(stdout.String()), nil
	}

	if _, err := gitRun(noAuthGitEnv, "init", "--quiet"); err != nil {
		return AutoFixResult{}, err
	}
	if _, err := gitRun(noAuthGitEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return AutoFixResult{}, err
	}

	// Phase 1: Fetch with short-lived askpass, then immediately purge before checkout/Manvi.
	fetchEnv, purgeFetchAuth, err := makeAskpassEnv("fetch", req.WriteToken)
	if err != nil {
		return AutoFixResult{}, err
	}
	_, fetchErr := gitRun(fetchEnv, "fetch", "--no-tags", "--depth=1", "origin", req.BaseSHA, req.HeadSHA)
	purgeFetchAuth()
	if fetchErr != nil {
		return AutoFixResult{}, fetchErr
	}

	// Check out a local branch matching refs/heads/<head_ref> at HeadSHA.
	if _, err := gitRun(noAuthGitEnv, "checkout", "-B", headRef, req.HeadSHA); err != nil {
		return AutoFixResult{}, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return AutoFixResult{}, err
	}
	if actualHead != req.HeadSHA {
		return AutoFixResult{}, fmt.Errorf("autofix checkout HEAD mismatch: got %s, expected %s", actualHead, req.HeadSHA)
	}

	manviBin, err := resolvePinnedBinary(repoDir, r.ManviBin)
	if err != nil {
		return AutoFixResult{}, fmt.Errorf("invalid manvi binary: %w", err)
	}
	var devCouncilBin string
	if strings.TrimSpace(r.DevCouncilBin) != "" {
		devCouncilBin, err = resolvePinnedBinary(repoDir, r.DevCouncilBin)
		if err != nil {
			return AutoFixResult{}, fmt.Errorf("invalid devcouncil binary: %w", err)
		}
	}
	for _, bin := range []string{r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return AutoFixResult{}, err
		}
	}

	// Phase 2: Run Manvi with signed BudgetEnvelopeClaims and branch-pinned push rule.
	resultOut := filepath.Join(workDir, "autofix-result.json")
	manviArgs := []string{
		"autofix",
		"--repo", repoDir,
		"--base", req.BaseSHA,
		"--head", req.HeadSHA,
		"--branch", headRef,
		"--result-out", resultOut,
	}
	// manviBin is operator-configured and verified outside the untrusted checkout by resolvePinnedBinary.
	cmd := exec.CommandContext(runCtx, manviBin, manviArgs...) // nosemgrep: go.lang.security.audit.dangerous-exec-command
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = workDir
	manviEnv := append(append([]string(nil), baseEnv...),
		"GOTOOLCHAIN=local",
		"WAYLODE_ALLOWED_PUSH_BRANCH="+headRef,
		fmt.Sprintf("WAYLODE_USD_CEILING_NANO=%d", req.AuthorizedUSDCeilingNano),
	)
	if strings.TrimSpace(req.BudgetEnvelope) != "" {
		manviEnv = append(manviEnv, "WAYLODE_BUDGET_ENVELOPE="+strings.TrimSpace(req.BudgetEnvelope))
	}
	cmd.Env = manviEnv
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	manviErr, timedOut := proc.RunBounded(runCtx, cmd.Run)

	var res AutoFixResult
	if rawRes, readErr := os.ReadFile(resultOut); readErr == nil {
		_ = json.Unmarshal(rawRes, &res)
	}
	if timedOut {
		return res, fmt.Errorf("manvi autofix did not finish within %s", timeout)
	}
	if res.BudgetExhausted {
		return res, nil
	}
	if manviErr != nil {
		return res, fmt.Errorf("manvi autofix failed: %w", manviErr)
	}

	newHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return res, err
	}
	if !gitrev.IsSHA40(newHead) {
		return res, fmt.Errorf("manvi autofix produced invalid HEAD SHA %q", newHead)
	}
	if newHead == req.HeadSHA {
		return res, errors.New("manvi autofix did not produce a new commit")
	}
	res.FixCommitSHA = newHead

	// Phase 3: Verify the resulting diff with read-only `devcouncil pr-gate` when configured.
	if devCouncilBin != "" {
		jsonOut := filepath.Join(workDir, "autofix-verify.json")
		verifyArgs := []string{
			"pr-gate",
			"--repo", repoDir,
			"--base", req.BaseSHA,
			"--head", newHead,
			"--mode", "enforce",
			"--format", "json",
			"--json-out", jsonOut,
			"--build-index=false",
			"--timeout", timeout.String(),
		}
		if r.DevMapBin != "" {
			verifyArgs = append(verifyArgs, "--devmap", r.DevMapBin)
		}
		if r.DCVerifyBin != "" {
			verifyArgs = append(verifyArgs, "--dcverify", r.DCVerifyBin)
		}
		if r.DCRedactBin != "" {
			verifyArgs = append(verifyArgs, "--dcredact", r.DCRedactBin)
		}
		// devCouncilBin is operator-configured and verified outside the untrusted checkout by resolvePinnedBinary.
		cmd := exec.CommandContext(runCtx, devCouncilBin, verifyArgs...) // nosemgrep: go.lang.security.audit.dangerous-exec-command
		proc.ConfigureGroup(cmd)
		cmd.WaitDelay = subprocessWaitDelay
		cmd.Dir = workDir
		cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
		vErr, vTimedOut := proc.RunBounded(runCtx, cmd.Run)
		if vTimedOut {
			return res, fmt.Errorf("autofix verification did not finish within %s", timeout)
		}
		vBytes, vReadErr := os.ReadFile(jsonOut)
		if vReadErr != nil {
			if vErr != nil {
				return res, fmt.Errorf("autofix verification failed: %w", vErr)
			}
			return res, fmt.Errorf("read autofix verification report: %w", vReadErr)
		}
		var report prgate.Report
		if err := json.Unmarshal(vBytes, &report); err != nil {
			return res, fmt.Errorf("decode autofix verification report: %w", err)
		}
		isDegraded := len(report.Degraded) > 0 || report.Summary.Degraded > 0 || len(report.Blast.Degraded) > 0 || report.Blast.Error || report.Outcome == prgate.OutcomeError
		if report.Outcome != prgate.OutcomeSuccess || isDegraded || report.Summary.BlockingFindings > 0 {
			return res, fmt.Errorf("autofix verification rejected candidate commit (%d blocking finding(s))", report.Summary.BlockingFindings)
		}
	}

	// Phase 4: Push strictly to refs/heads/<head_ref> using a short-lived askpass helper.
	pushEnv, purgePushAuth, err := makeAskpassEnv("push", req.WriteToken)
	if err != nil {
		return res, err
	}
	defer purgePushAuth()
	targetRefspec := fmt.Sprintf("HEAD:refs/heads/%s", headRef)
	if _, err := gitRun(pushEnv, "push", "origin", targetRefspec); err != nil {
		return res, err
	}
	res.Pushed = true
	return res, nil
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

func resolvePinnedBinary(repoDir, bin string) (string, error) {
	trimmed := strings.TrimSpace(bin)
	if trimmed == "" {
		return "", errors.New("binary path is empty")
	}
	resolved, err := exec.LookPath(trimmed)
	if err != nil {
		return "", fmt.Errorf("resolve binary %q: %w", trimmed, err)
	}
	abs, err := filepath.Abs(resolved)
	if err != nil {
		return "", fmt.Errorf("resolve absolute binary path %q: %w", resolved, err)
	}
	if err := ensurePathOutside(repoDir, abs); err != nil {
		return "", err
	}
	info, err := os.Stat(abs)
	if err != nil {
		return "", fmt.Errorf("stat binary %q: %w", abs, err)
	}
	if info.IsDir() {
		return "", fmt.Errorf("refusing directory %q as executable binary", abs)
	}
	return abs, nil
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
