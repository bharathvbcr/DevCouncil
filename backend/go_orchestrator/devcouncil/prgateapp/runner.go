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
	"sort"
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
const (
	subprocessWaitDelay      = 5 * time.Second
	maxGitStdoutBytes        = 16 << 20 // 16 MiB cap on git stdout
	maxSubprocessStderrBytes = 1 << 20  // 1 MiB cap on subprocess stderr
	maxDevCouncilStdoutBytes = 4 << 20  // 4 MiB cap on devcouncil stdout
	maxDevMapBlastStdout     = 64 << 20 // 64 MiB cap matching devmap.DecodeBlast
)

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
	EventKind         string // IndexKindPullRequest or IndexKindMergeGroup
	Private           bool
	PeerHeadSHAs      []string // active peer head SHAs to test via git merge-tree on merge_group
	Siblings          []SiblingPR
	InspectedSiblings int
	DedupDegraded     []string
}

// MergeConflict records a textual merge conflict detected by `git merge-tree`.
type MergeConflict struct {
	PeerHeadSHA string
	Files       []string
}

// RunResult carries the `devcouncil pr-gate` report together with canonical
// patch-id, hashed DevMap symbol fingerprints, and merge-tree conflict results.
type RunResult struct {
	Report          prgate.Report
	PatchID         string
	EmptyDiff       bool
	ChangedFiles    []string
	HashedSymbolIDs []string
	SymbolFiles     map[string]string
	MergeConflicts  []MergeConflict
	AnalysisErr     error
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

// ExtendedRunner is implemented by runners (including CLIRunner) that also
// compute canonical patch-ids, hashed DevMap symbol fingerprints, and
// merge-tree conflict checks inside the ephemeral workdir after auth purge.
type ExtendedRunner interface {
	RunExtended(ctx context.Context, req RunRequest) (RunResult, error)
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
// or merge_group peer commits into an ephemeral temporary directory (treating
// the checkout strictly as untrusted data) and runs `devcouncil pr-gate`,
// Manvi `dcverify`, local `git patch-id` / `git merge-tree` deduplication, and
// DevMap blast symbol analysis.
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
	peerSHAs        []string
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
		stdout, err := runHardenedGit(runCtx, repoDir, env, nil, args...)
		if err != nil {
			return "", err
		}
		return strings.TrimSpace(string(stdout)), nil
	}

	peerSHAs := uniqueValidPeerSHAs(req.PeerHeadSHAs, req.BaseSHA, req.HeadSHA)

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

	if (req.EventKind == IndexKindMergeGroup || req.EventType == "merge_group") && len(peerSHAs) > 0 {
		fetchArgs := append([]string{"fetch", "--no-tags", "--depth=1", "origin"}, peerSHAs...)
		if _, err := gitRun(fetchEnv, fetchArgs...); err != nil {
			return nil, fmt.Errorf("fetch merge_group peer commits: %w", err)
		}
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `git diff`, `git patch-id`, `git merge-tree`,
	// `dcverify`, `devmap`, or `devcouncil pr-gate`.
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
		peerSHAs:        peerSHAs,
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

	// Resolve and validate all pinned tool binaries so they are absolute paths
	// strictly outside the untrusted checkout before any subprocess runs.
	devCouncilBin, err := resolveBinaryOutside(checkout.repoDir, r.DevCouncilBin)
	if err != nil {
		return SuiteResult{}, err
	}
	devMapBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DevMapBin)
	if err != nil {
		return SuiteResult{}, err
	}
	dcVerifyBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DCVerifyBin)
	if err != nil {
		return SuiteResult{}, err
	}
	dcRedactBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DCRedactBin)
	if err != nil {
		return SuiteResult{}, err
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
	verifyReport := runManviVerifyStage(runCtx, checkout.repoDir, req.BaseSHA, req.HeadSHA, dcVerifyBin)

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
	if devMapBin != "" {
		args = append(args, "--devmap", devMapBin)
	}
	if dcVerifyBin != "" {
		args = append(args, "--dcverify", dcVerifyBin)
	}
	if dcRedactBin != "" {
		args = append(args, "--dcredact", dcRedactBin)
	}

	cmd, err := commandForPinnedBinary(runCtx, checkout.repoDir, devCouncilBin, args...)
	if err != nil {
		return SuiteResult{}, err
	}
	cmd.Dir = checkout.workDir
	cmd.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	stdout := &proc.CappedBuffer{Limit: maxDevCouncilStdoutBytes}
	stderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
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

// RunExtended performs an ephemeral shallow fetch of base and head commits —
// deepening in bounded exponential steps until `git merge-base` succeeds —
// followed by (for merge_group) peer commits, with hooks, fsmonitor,
// global/system gitconfig, and file:// protocol disabled, strict allowlisted
// subprocess environment, and credentials deleted immediately after `git fetch`
// — before `git checkout`, `git diff`, `git patch-id`, `git merge-tree`,
// `devcouncil pr-gate`, or `devmap blast` execute.
func (r *CLIRunner) RunExtended(ctx context.Context, req RunRequest) (RunResult, error) {
	if strings.TrimSpace(r.DevCouncilBin) == "" {
		return RunResult{}, errors.New("devcouncil binary path is not configured")
	}

	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return RunResult{}, err
	}
	defer checkout.cleanup()

	// Resolve and validate all pinned tool binaries so they are absolute paths
	// strictly outside the untrusted checkout before any subprocess runs.
	devCouncilBin, err := resolveBinaryOutside(checkout.repoDir, r.DevCouncilBin)
	if err != nil {
		return RunResult{}, err
	}
	devMapBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DevMapBin)
	if err != nil {
		return RunResult{}, err
	}
	dcVerifyBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DCVerifyBin)
	if err != nil {
		return RunResult{}, err
	}
	dcRedactBin, err := resolveOptionalBinaryOutside(checkout.repoDir, r.DCRedactBin)
	if err != nil {
		return RunResult{}, err
	}

	// Compute canonical patch-id and changed files strictly after auth purge.
	patchID, emptyDiff, err := computeCanonicalPatchID(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return RunResult{}, fmt.Errorf("compute canonical patch-id: %w", err)
	}
	changedFiles, err := computeChangedFiles(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA)
	if err != nil {
		return RunResult{}, fmt.Errorf("compute changed files: %w", err)
	}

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
	if devMapBin != "" {
		args = append(args, "--devmap", devMapBin)
	}
	if dcVerifyBin != "" {
		args = append(args, "--dcverify", dcVerifyBin)
	}
	if dcRedactBin != "" {
		args = append(args, "--dcredact", dcRedactBin)
	}

	cmd, err := commandForPinnedBinary(runCtx, checkout.repoDir, devCouncilBin, args...)
	if err != nil {
		return RunResult{}, err
	}
	cmd.Dir = checkout.workDir
	cmd.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	stdout := &proc.CappedBuffer{Limit: maxDevCouncilStdoutBytes}
	stderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)

	// A run cut off at its deadline is not a verdict, whatever it left in
	// --json-out: the report may be one the killed process was still writing.
	if timedOut {
		return RunResult{}, fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
	}

	// `devcouncil pr-gate` exits 1 on findings and 2 on degraded/error while
	// still emitting a valid JSON report to `--json-out`.
	reportBytes, readErr := os.ReadFile(jsonOut)
	if readErr != nil {
		if runErr != nil {
			return RunResult{}, fmt.Errorf("devcouncil pr-gate execution failed: %w", runErr)
		}
		return RunResult{}, fmt.Errorf("read pr-gate report: %w", readErr)
	}
	var report prgate.Report
	if err := json.Unmarshal(reportBytes, &report); err != nil {
		return RunResult{}, fmt.Errorf("decode pr-gate report: %w", err)
	}

	result := RunResult{
		Report:       report,
		PatchID:      patchID,
		EmptyDiff:    emptyDiff,
		ChangedFiles: changedFiles,
	}

	// Extract hashed DevMap Seeds and Impacted symbol fingerprints.
	// On merge_group events, DevMap symbol analysis is required (fail closed if missing or degraded).
	if devMapBin != "" {
		blast, blastErr := runDevMapBlast(runCtx, devMapBin, checkout.workDir, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA)
		if blastErr != nil {
			result.AnalysisErr = fmt.Errorf("devmap blast symbol extraction failed: %w", blastErr)
		} else {
			qual := prgate.QualifyBlast(blast, nil, req.HeadSHA)
			if qual.Error || len(qual.Degraded) > 0 {
				result.AnalysisErr = fmt.Errorf("devmap blast symbol extraction degraded (error=%t code=%q degraded=%d)", qual.Error, qual.ErrorCode, len(qual.Degraded))
			} else {
				result.HashedSymbolIDs, result.SymbolFiles = ExtractHashedSymbols(blast)
			}
		}
	} else if req.EventKind == IndexKindMergeGroup || req.EventType == "merge_group" {
		result.AnalysisErr = errors.New("devmap binary is required for merge_group symbol collision analysis")
	}

	// For merge_group checks, simulate 3-way merge conflicts against active peer heads.
	if (req.EventKind == IndexKindMergeGroup || req.EventType == "merge_group") && len(checkout.peerSHAs) > 0 {
		for _, peerSHA := range checkout.peerSHAs {
			conflicted, files, mergeErr := simulateMergeConflicts(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA, peerSHA)
			if mergeErr != nil {
				if result.AnalysisErr == nil {
					result.AnalysisErr = fmt.Errorf("merge-tree simulation failed: %w", mergeErr)
				}
				break
			}
			if conflicted {
				result.MergeConflicts = append(result.MergeConflicts, MergeConflict{
					PeerHeadSHA: peerSHA,
					Files:       files,
				})
			}
		}
	}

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

	devMapBin, err := resolveBinaryOutside(checkout.repoDir, r.DevMapBin)
	if err != nil {
		return InternalReviewSlice{}, err
	}

	client := devmap.New(devMapBin, checkout.repoDir)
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

func hardenedGitArgs(args ...string) []string {
	return append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
	}, args...)
}

func hardenedGitConfigEnv(env []string) []string {
	return append(append([]string(nil), env...),
		"GIT_CONFIG_COUNT=4",
		"GIT_CONFIG_KEY_0=core.hooksPath",
		"GIT_CONFIG_VALUE_0=/dev/null",
		"GIT_CONFIG_KEY_1=core.fsmonitor",
		"GIT_CONFIG_VALUE_1=false",
		"GIT_CONFIG_KEY_2=protocol.file.allow",
		"GIT_CONFIG_VALUE_2=never",
		"GIT_CONFIG_KEY_3=submodule.recurse",
		"GIT_CONFIG_VALUE_3=false",
	)
}

func newHardenedGitCmd(ctx context.Context, repoDir string, env []string, args ...string) *exec.Cmd {
	cmd := exec.CommandContext(ctx, "git", hardenedGitArgs(args...)...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = repoDir
	cmd.Env = env
	return cmd
}

func runHardenedGit(ctx context.Context, repoDir string, env []string, stdin []byte, args ...string) ([]byte, error) {
	cmd := newHardenedGitCmd(ctx, repoDir, env, args...)
	if stdin != nil {
		cmd.Stdin = bytes.NewReader(stdin)
	}
	stdout := &proc.CappedBuffer{Limit: maxGitStdoutBytes}
	stderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return nil, fmt.Errorf("git %s did not finish within the run's deadline", args[0])
	}
	if err != nil {
		return nil, fmt.Errorf("git %s failed: %w", args[0], err)
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("git %s output exceeded %d byte limit", args[0], maxGitStdoutBytes)
	}
	return stdout.Bytes(), nil
}

// countingReader wraps an io.Reader and records whether any bytes were read.
type countingReader struct {
	r io.Reader
	n int64
}

func (c *countingReader) Read(p []byte) (int, error) {
	n, err := c.r.Read(p)
	c.n += int64(n)
	return n, err
}

// computeCanonicalPatchID computes the canonical `git patch-id --stable` digest
// by streaming `git diff --no-ext-diff --no-textconv --binary <base> <head>`
// directly into `git patch-id --stable` without buffering the diff in memory,
// matching GitPulse-labs/src-tauri/src/github/orchestrate.rs.
func computeCanonicalPatchID(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) (string, bool, error) {
	pipeCtx, cancel := context.WithCancel(ctx)
	defer cancel()

	diffCmd := newHardenedGitCmd(pipeCtx, repoDir, env,
		"diff", "--no-ext-diff", "--no-textconv", "--binary", baseSHA, headSHA,
	)
	diffStderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	diffCmd.Stderr = diffStderr

	diffOut, err := diffCmd.StdoutPipe()
	if err != nil {
		return "", false, fmt.Errorf("git diff pipe: %w", err)
	}

	patchCmd := newHardenedGitCmd(pipeCtx, repoDir, env, "patch-id", "--stable")
	counter := &countingReader{r: diffOut}
	patchCmd.Stdin = counter
	patchStdout := &proc.CappedBuffer{Limit: 4096}
	patchStderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	patchCmd.Stdout = patchStdout
	patchCmd.Stderr = patchStderr

	var diffErr, patchErr error
	runErr, timedOut := proc.RunBounded(pipeCtx, func() error {
		if err := diffCmd.Start(); err != nil {
			diffErr = fmt.Errorf("start git diff: %w", err)
			return diffErr
		}
		if err := patchCmd.Start(); err != nil {
			cancel()
			_ = diffCmd.Wait()
			patchErr = fmt.Errorf("start git patch-id: %w", err)
			return patchErr
		}
		patchErr = patchCmd.Wait()
		if patchErr != nil {
			cancel()
		}
		diffErr = diffCmd.Wait()
		if diffErr != nil {
			return fmt.Errorf("git diff failed: %w", diffErr)
		}
		if patchErr != nil {
			return fmt.Errorf("git patch-id failed: %w", patchErr)
		}
		return nil
	})
	if timedOut {
		return "", false, errors.New("git patch-id pipeline did not finish within the run's deadline")
	}
	if runErr != nil {
		return "", false, runErr
	}
	if patchStdout.Overflowed() {
		return "", false, errors.New("git patch-id output exceeded limit")
	}
	if counter.n == 0 {
		return "", true, nil
	}
	fields := strings.Fields(patchStdout.String())
	if len(fields) == 0 {
		return "", true, nil
	}
	return fields[0], false, nil
}

func computeChangedFiles(ctx context.Context, repoDir string, env []string, baseSHA, headSHA string) ([]string, error) {
	outBytes, err := runHardenedGit(ctx, repoDir, env, nil,
		"diff", "--no-ext-diff", "--no-textconv", "--name-only", baseSHA, headSHA,
	)
	if err != nil {
		return nil, err
	}
	seen := make(map[string]struct{})
	var files []string
	for _, line := range strings.Split(string(outBytes), "\n") {
		p := strings.TrimSpace(line)
		if p == "" {
			continue
		}
		if gitrev.CheckRepoPath(p) != nil {
			continue
		}
		if _, ok := seen[p]; ok {
			continue
		}
		seen[p] = struct{}{}
		files = append(files, p)
	}
	sort.Strings(files)
	return files, nil
}

// simulateMergeConflicts runs strictly local `git merge-tree --write-tree --no-messages`
// (with `--merge-base=<baseSHA>` when provided so shallow fetches work) to detect
// textual merge conflicts without touching the working tree or index.
func simulateMergeConflicts(ctx context.Context, repoDir string, env []string, baseSHA, headSHA, peerHeadSHA string) (bool, []string, error) {
	args := []string{"merge-tree", "--write-tree", "--no-messages"}
	if gitrev.IsSHA40(baseSHA) {
		args = append(args, "--merge-base="+baseSHA)
	}
	args = append(args, headSHA, peerHeadSHA)

	cmd := newHardenedGitCmd(ctx, repoDir, env, args...)
	stdout := &proc.CappedBuffer{Limit: maxGitStdoutBytes}
	stderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return false, nil, errors.New("git merge-tree did not finish within the run's deadline")
	}
	if err == nil {
		return false, nil, nil
	}
	var exitErr *exec.ExitError
	if !errors.As(err, &exitErr) || exitErr.ExitCode() != 1 {
		return false, nil, fmt.Errorf("git merge-tree failed: %w", err)
	}
	if stdout.Overflowed() {
		return false, nil, fmt.Errorf("git merge-tree output exceeded %d byte limit", maxGitStdoutBytes)
	}

	// Exit status 1 indicates merge conflicts; parse conflicted file paths from stdout.
	lines := strings.Split(stdout.String(), "\n")
	seen := make(map[string]struct{})
	var files []string
	for i := 1; i < len(lines); i++ {
		_, path, ok := strings.Cut(lines[i], "\t")
		if !ok {
			continue
		}
		trimmed := strings.TrimSpace(path)
		if trimmed == "" || gitrev.CheckRepoPath(trimmed) != nil {
			continue
		}
		if _, dup := seen[trimmed]; dup {
			continue
		}
		seen[trimmed] = struct{}{}
		files = append(files, trimmed)
	}
	sort.Strings(files)
	return true, files, nil
}

// runDevMapBlast executes a pinned, validated absolute devmap binary from
// workDir (never from the untrusted repoDir) with hardened git environment
// variables and bounded output buffers.
func runDevMapBlast(ctx context.Context, devmapBin, workDir, repoDir string, noAuthGitEnv []string, baseSHA string) (*devmap.Blast, error) {
	if !gitrev.IsSHA40(baseSHA) {
		return nil, errors.New("invalid base SHA for devmap blast")
	}
	cmd, err := commandForPinnedBinary(ctx, repoDir, devmapBin, "--root", repoDir, "--json", "blast", "--since="+baseSHA)
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(workDir) != "" {
		cmd.Dir = workDir
	}
	cmd.Env = append(hardenedGitConfigEnv(noAuthGitEnv), "GOTOOLCHAIN=local")
	stdout := &proc.CappedBuffer{Limit: maxDevMapBlastStdout}
	stderr := &proc.CappedBuffer{Limit: maxSubprocessStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return nil, errors.New("devmap blast did not finish within the run's deadline")
	}
	if err != nil {
		return nil, fmt.Errorf("devmap blast failed: %w", err)
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("devmap blast output exceeded %d byte limit", maxDevMapBlastStdout)
	}
	return devmap.DecodeBlast(stdout.Bytes())
}

func uniqueValidPeerSHAs(peers []string, baseSHA, headSHA string) []string {
	seen := make(map[string]struct{}, len(peers))
	var out []string
	for _, sha := range peers {
		sha = strings.TrimSpace(sha)
		if !gitrev.IsSHA40(sha) || sha == headSHA || sha == baseSHA {
			continue
		}
		if _, ok := seen[sha]; ok {
			continue
		}
		seen[sha] = struct{}{}
		out = append(out, sha)
	}
	sort.Strings(out)
	return out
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

// commandForPinnedBinary resolves candidate to a canonical absolute path
// strictly outside repoDir and returns an *exec.Cmd bound to ctx without
// performing a secondary PATH lookup.
func commandForPinnedBinary(ctx context.Context, repoDir, candidate string, args ...string) (*exec.Cmd, error) {
	resolvedAbsBin, err := resolveBinaryOutside(repoDir, candidate)
	if err != nil {
		return nil, err
	}
	// Construct a context-bound Cmd using a static placeholder so os/exec does
	// not perform a secondary PATH lookup, then bind the validated absolute path.
	cmd := exec.CommandContext(ctx, "./pinned", args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Path = resolvedAbsBin
	cmd.Args[0] = resolvedAbsBin
	return cmd, nil
}

func resolveOptionalBinaryOutside(repoDir, candidate string) (string, error) {
	if strings.TrimSpace(candidate) == "" {
		return "", nil
	}
	return resolveBinaryOutside(repoDir, candidate)
}

// resolveBinaryOutside resolves a configured tool binary to a canonical
// absolute path strictly outside the untrusted repository checkout.
// Bare command names are resolved via proc.LookPathOutside; relative paths
// are rejected so exec.CommandContext with a different cmd.Dir can never
// execute a binary planted inside the untrusted checkout.
func resolveBinaryOutside(repoDir, candidate string) (string, error) {
	candidate = strings.TrimSpace(candidate)
	if candidate == "" {
		return "", errors.New("binary path is empty")
	}
	if !filepath.IsAbs(candidate) {
		if strings.ContainsRune(candidate, filepath.Separator) || strings.ContainsRune(candidate, '/') {
			return "", fmt.Errorf("refusing relative binary path %q; configure an absolute path", candidate)
		}
		found, err := proc.LookPathOutside(candidate, repoDir)
		if err != nil {
			return "", fmt.Errorf("resolve binary %q outside checkout: %w", candidate, err)
		}
		candidate = found
	}
	absCand, err := filepath.Abs(candidate)
	if err != nil {
		return "", fmt.Errorf("resolve absolute binary path %q: %w", candidate, err)
	}
	resolved, err := filepath.EvalSymlinks(absCand)
	if err != nil {
		return "", fmt.Errorf("resolve binary symlink %q: %w", candidate, err)
	}
	if err := ensurePathOutside(repoDir, resolved); err != nil {
		return "", err
	}
	return resolved, nil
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
