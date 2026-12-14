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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prdedup"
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

// RunRequest carries the validated PR parameters handed to a gate Runner.
type RunRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseRef      string
	BaseSHA      string
	HeadSHA      string
	PullNumber   int
	Private      bool
}

// MergeGroupRunRequest carries the validated merge_group parameters handed to a
// MergeGroupRunner.
type MergeGroupRunRequest struct {
	Owner        string
	Repo         string
	CloneURL     string
	InstallToken string
	BaseRef      string
	BaseSHA      string
	HeadRef      string
	HeadSHA      string
	Private      bool
}

// MergeGroupRunResult holds the textual merge-tree conflict simulation and the
// qualified PR Gate / DevMap blast report for a merge_group candidate.
type MergeGroupRunResult struct {
	MergeTree prdedup.MergeTreeResult
	Report    prgate.Report
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// MergeGroupRunner executes `git merge-tree --write-tree --no-messages` and
// DevMap blast analysis against a GitHub `merge_group` candidate.
type MergeGroupRunner interface {
	RunMergeGroup(ctx context.Context, req MergeGroupRunRequest) (MergeGroupRunResult, error)
}

// CLIRunner shallow-clones the PR head and base commits into an ephemeral
// temporary directory (treating the checkout strictly as untrusted data) and
// runs the pinned external `devcouncil pr-gate` binary.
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

// Run performs an ephemeral shallow fetch of base and head commits — deepening
// in bounded exponential steps until `git merge-base` succeeds — with hooks,
// fsmonitor, global/system gitconfig, and file:// protocol disabled, strict
// allowlisted subprocess environment, and credentials deleted immediately after
// the fetch loop before `git checkout`, `git patch-id`, or `devcouncil pr-gate` runs.
func (r *CLIRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	timeout := r.effectiveTimeout()
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	ephem, cleanup, err := r.prepareEphemeralCheckout(runCtx, req.CloneURL, req.InstallToken, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return prgate.Report{}, err
	}
	defer cleanup()

	report, err := r.runPRGateCLI(runCtx, ephem, req.BaseSHA, req.HeadSHA, timeout)
	if err != nil {
		return prgate.Report{}, err
	}
	if pid, pidErr := prdedup.ComputeCanonicalPatchID(runCtx, ephem.repoDir, ephem.mergeBase, req.HeadSHA); pidErr == nil {
		report.PatchID = pid.PatchID
		report.EmptyDiff = pid.Empty
	}
	return report, nil
}

// RunMergeGroup runs `git merge-tree --write-tree --no-messages` conflict
// simulation and `devcouncil pr-gate` (for DevMap blast qualification & symbol
// hashes) in an ephemeral checkout with credentials purged immediately after fetch.
func (r *CLIRunner) RunMergeGroup(ctx context.Context, req MergeGroupRunRequest) (MergeGroupRunResult, error) {
	timeout := r.effectiveTimeout()
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	ephem, cleanup, err := r.prepareEphemeralCheckout(runCtx, req.CloneURL, req.InstallToken, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return MergeGroupRunResult{}, err
	}
	defer cleanup()

	mtRes, err := prdedup.SimulateMergeConflicts(runCtx, ephem.repoDir, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return MergeGroupRunResult{}, fmt.Errorf("simulate merge conflicts: %w", err)
	}

	report, err := r.runPRGateCLI(runCtx, ephem, req.BaseSHA, req.HeadSHA, timeout)
	if err != nil {
		return MergeGroupRunResult{}, err
	}
	if pid, pidErr := prdedup.ComputeCanonicalPatchID(runCtx, ephem.repoDir, ephem.mergeBase, req.HeadSHA); pidErr == nil {
		report.PatchID = pid.PatchID
		report.EmptyDiff = pid.Empty
	}
	return MergeGroupRunResult{
		MergeTree: mtRes,
		Report:    report,
	}, nil
}

func (r *CLIRunner) effectiveTimeout() time.Duration {
	if r.Timeout > 0 {
		return r.Timeout
	}
	return 5 * time.Minute
}

type ephemeralCheckout struct {
	workDir   string
	repoDir   string
	baseEnv   []string
	mergeBase string
}

func (r *CLIRunner) prepareEphemeralCheckout(runCtx context.Context, cloneURL, installToken, baseSHA, headSHA string) (ephemeralCheckout, func(), error) {
	noop := func() {}
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return ephemeralCheckout{}, noop, errors.New("invalid base or head commit SHA")
	}
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return ephemeralCheckout{}, noop, errors.New("devcouncil binary path is not configured")
	}
	if strings.TrimSpace(cloneURL) == "" {
		return ephemeralCheckout{}, noop, errors.New("repository clone URL is empty")
	}
	if !strings.HasPrefix(cloneURL, "https://") && !isLoopbackHTTP(cloneURL) {
		return ephemeralCheckout{}, noop, errors.New("refusing non-HTTPS repository clone URL")
	}

	workDir, err := os.MkdirTemp("", "devcouncil-app-run-*")
	if err != nil {
		return ephemeralCheckout{}, noop, fmt.Errorf("create ephemeral workdir: %w", err)
	}
	cleanup := func() { _ = os.RemoveAll(workDir) }
	success := false
	defer func() {
		if !success {
			cleanup()
		}
	}()

	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")
	for _, d := range []string{repoDir, homeDir, tmpSubDir} {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return ephemeralCheckout{}, noop, err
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
	if strings.TrimSpace(installToken) != "" {
		askpassPath = filepath.Join(workDir, "askpass.sh")
		tokenPath = filepath.Join(workDir, "token")
		if err := os.WriteFile(tokenPath, []byte(installToken), 0o600); err != nil {
			return ephemeralCheckout{}, noop, err
		}
		script := fmt.Sprintf("#!/bin/sh\ncase \"$1\" in\n  *Username*) printf 'x-access-token\\n' ;;\n  *) cat %q ;;\nesac\n", tokenPath)
		if err := os.WriteFile(askpassPath, []byte(script), 0o700); err != nil {
			_ = os.Remove(tokenPath)
			return ephemeralCheckout{}, noop, err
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
		return ephemeralCheckout{}, noop, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", cloneURL); err != nil {
		return ephemeralCheckout{}, noop, err
	}
	// Avoid --filter=blob:none: partial clones configure a promisor remote that
	// triggers lazy network fetches during checkout and `devcouncil pr-gate`,
	// breaking private repositories after purgeAuthFiles() deletes the token.
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", baseSHA, headSHA); err != nil {
		return ephemeralCheckout{}, noop, err
	}

	shallowPath := filepath.Join(repoDir, ".git", "shallow")
	fetchedDepth := initialDepth
	deepenStep := initialDepth
	var resolvedMergeBase string
	for attempt := 0; ; attempt++ {
		mb, mbErr := gitRun(noAuthGitEnv, "merge-base", baseSHA, headSHA)
		if mbErr == nil && gitrev.IsSHA40(mb) {
			resolvedMergeBase = mb
			break
		}
		if runCtx.Err() != nil {
			if mbErr != nil {
				return ephemeralCheckout{}, noop, mbErr
			}
			return ephemeralCheckout{}, noop, runCtx.Err()
		}
		if _, statErr := os.Stat(shallowPath); statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if mbErr != nil {
					return ephemeralCheckout{}, noop, fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", mbErr)
				}
				return ephemeralCheckout{}, noop, fmt.Errorf("git merge-base returned invalid commit SHA %q after fetching full reachable history", mb)
			}
			return ephemeralCheckout{}, noop, fmt.Errorf("stat shallow marker: %w", statErr)
		}
		if attempt >= maxDeepenAttempts || fetchedDepth >= maxDepth {
			if mbErr != nil {
				return ephemeralCheckout{}, noop, fmt.Errorf("git merge-base did not resolve within shallow fetch depth limit (%d): %w", fetchedDepth, mbErr)
			}
			return ephemeralCheckout{}, noop, fmt.Errorf("git merge-base returned invalid commit SHA %q within shallow fetch depth limit (%d)", mb, fetchedDepth)
		}
		step := deepenStep
		if remaining := maxDepth - fetchedDepth; step > remaining {
			step = remaining
		}
		if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin", baseSHA, headSHA); err != nil {
			return ephemeralCheckout{}, noop, err
		}
		fetchedDepth += step
		deepenStep *= 2
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `devcouncil pr-gate`.
	purgeAuthFiles()

	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", headSHA); err != nil {
		return ephemeralCheckout{}, noop, err
	}
	actualHead, err := gitRun(noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil {
		return ephemeralCheckout{}, noop, err
	}
	if actualHead != headSHA {
		return ephemeralCheckout{}, noop, fmt.Errorf("checkout HEAD mismatch: got %s, expected %s", actualHead, headSHA)
	}

	// Ensure all pinned tool binaries live strictly outside the untrusted checkout.
	for _, bin := range []string{r.DevCouncilBin, r.DevMapBin, r.DCVerifyBin, r.DCRedactBin} {
		if bin == "" {
			continue
		}
		if err := ensurePathOutside(repoDir, bin); err != nil {
			return ephemeralCheckout{}, noop, err
		}
	}

	success = true
	return ephemeralCheckout{
		workDir:   workDir,
		repoDir:   repoDir,
		baseEnv:   baseEnv,
		mergeBase: resolvedMergeBase,
	}, cleanup, nil
}

func (r *CLIRunner) runPRGateCLI(runCtx context.Context, ephem ephemeralCheckout, baseSHA, headSHA string, timeout time.Duration) (prgate.Report, error) {
	jsonOut := filepath.Join(ephem.workDir, "pr-gate.json")
	args := []string{
		"pr-gate",
		"--repo", ephem.repoDir,
		"--base", baseSHA,
		"--head", headSHA,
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
	cmd.Dir = ephem.workDir
	cmd.Env = append(append([]string(nil), ephem.baseEnv...), "GOTOOLCHAIN=local")
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	// A run cut off at its deadline is not a verdict, whatever it left in
	// --json-out: the report may be one the killed process was still writing.
	if timedOut {
		return prgate.Report{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return prgate.Report{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return prgate.Report{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return prgate.Report{}, fmt.Errorf("decode pr-gate report: %w", err)
	}
	return report, nil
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
