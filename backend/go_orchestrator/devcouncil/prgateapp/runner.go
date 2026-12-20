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
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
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
	// defaultBaseIndexBuildTimeout bounds Stage 4's isolated base-commit
	// `devmap build` so a slow index build degrades cleanly within the run timeout.
	defaultBaseIndexBuildTimeout = 60 * time.Second
)

// RunRequest carries the validated PR or merge_group parameters handed to a gate Runner.
type RunRequest struct {
	InstallationID    int64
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
	VerdictCache      *VerdictCache
	ToolVersion       string
}

// SuiteResult aggregates all three hosted PR Gate verification stages executed
// against a single ephemeral checkout.
type SuiteResult struct {
	PRGate                prgate.Report
	PRGateErr             error
	Verify                VerifyReport
	Dedup                 DedupReport
	ShortCircuitedByDedup bool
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

// DedupOnlyRunner executes only lightweight sibling overlap verification
// (Stage 1 local patch-id/merge-tree and Stage 4 merge-queue planning when
// siblings are present), skipping Stage 2 (Manvi verify) and Stage 3
// (`devcouncil pr-gate`) on exact commit-pair verdict cache hits.
type DedupOnlyRunner interface {
	RunDedupOnly(ctx context.Context, req RunRequest) (DedupReport, error)
}

// ToolVersionProvider optionally exposes a deterministic tool version salt
// used to invalidate cached verdicts across binary upgrades.
type ToolVersionProvider interface {
	ToolVersion() string
}

type cachedDevMapIdentity struct {
	binPath       string
	fileSize      int64
	modTimeUnix   int64
	binaryVersion string
	schemaVersion int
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
	SnapshotCache     *SnapshotCache

	identityMu sync.Mutex
	devmapID   *cachedDevMapIdentity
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

func runHardenedGit(ctx context.Context, dir string, env []string, args ...string) (string, error) {
	hardened := append([]string{
		"-c", "core.hooksPath=/dev/null",
		"-c", "core.fsmonitor=false",
		"-c", "protocol.file.allow=never",
		"-c", "submodule.recurse=false",
	}, args...)
	cmd := exec.CommandContext(ctx, "git", hardened...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = dir
	cmd.Env = env
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return "", fmt.Errorf("git %s did not finish within the run's deadline", args[0])
	}
	if err != nil {
		return "", fmt.Errorf("git %s failed: %w", args[0], err)
	}
	return strings.TrimSpace(stdout.String()), nil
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
		return runHardenedGit(runCtx, repoDir, env, args...)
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

	// Fetch a bounded set of overlapping sibling PR base/head SHAs with bounded
	// deepening while fetchEnv still holds credentials; purge immediately afterward.
	dedupDegraded := append([]string(nil), req.DedupDegraded...)
	var fetchedSiblings []SiblingPR
	for _, sib := range req.Siblings {
		if len(fetchedSiblings) >= MaxSiblingFetches {
			dedupDegraded = append(dedupDegraded, "sibling_fetches_truncated")
			break
		}
		if !gitrev.IsSHA40(sib.HeadSHA) {
			dedupDegraded = append(dedupDegraded, fmt.Sprintf("invalid_sibling_sha_pr_%d", sib.Number))
			continue
		}
		sibBaseRef := req.BaseSHA
		if sib.BaseSHA != "" {
			if !gitrev.IsSHA40(sib.BaseSHA) {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("invalid_sibling_base_sha_pr_%d", sib.Number))
				continue
			}
			sibBaseRef = sib.BaseSHA
		}

		fetchArgs := []string{"fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", sib.HeadSHA}
		if sibBaseRef != sib.HeadSHA && sibBaseRef != req.BaseSHA && sibBaseRef != req.HeadSHA {
			fetchArgs = append(fetchArgs, sibBaseRef)
		}
		if _, err := gitRun(fetchEnv, fetchArgs...); err != nil {
			dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_fetch_failed_pr_%d", sib.Number))
			continue
		}

		sibFetchedDepth := initialDepth
		sibDeepenStep := initialDepth
		sibResolved := false
		for attempt := 0; ; attempt++ {
			sibMB, sibMBErr := gitRun(noAuthGitEnv, "merge-base", sibBaseRef, sib.HeadSHA)
			commonMB, commonMBErr := gitRun(noAuthGitEnv, "merge-base", req.HeadSHA, sib.HeadSHA)
			sibOK := sibMBErr == nil && gitrev.IsSHA40(sibMB)
			commonOK := commonMBErr == nil && gitrev.IsSHA40(commonMB)
			if sibOK && commonOK {
				sibResolved = true
				break
			}
			if runCtx.Err() != nil {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
				break
			}
			if _, statErr := os.Stat(shallowPath); statErr != nil {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
				break
			}
			if attempt >= maxDeepenAttempts || sibFetchedDepth >= maxDepth {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_merge_base_failed_pr_%d", sib.Number))
				break
			}
			step := sibDeepenStep
			if remaining := maxDepth - sibFetchedDepth; step > remaining {
				step = remaining
			}
			deepenRefs := uniqueRefs(sib.HeadSHA, func() string {
				if !sibOK {
					return sibBaseRef
				}
				return ""
			}(), func() string {
				if !commonOK {
					return req.HeadSHA
				}
				return ""
			}())
			deepenArgs := append([]string{"fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin"}, deepenRefs...)
			if _, err := gitRun(fetchEnv, deepenArgs...); err != nil {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_fetch_failed_pr_%d", sib.Number))
				break
			}
			sibFetchedDepth += step
			sibDeepenStep *= 2
		}
		if sibResolved {
			fetchedSiblings = append(fetchedSiblings, sib)
		}
	}
	dedupDegraded = dedupAndSortStrings(dedupDegraded)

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
	if res.ShortCircuitedByDedup {
		return prgate.Report{}, errors.New("PR Gate evaluation short-circuited by Stage 1 deduplication collision")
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
	dedupReport := runLocalDedupWithDevMap(
		runCtx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		r.DevMapBin,
		req.BaseSHA,
		req.HeadSHA,
		req.BaseRef,
		checkout.fetchedSiblings,
		inspectedCount,
		checkout.dedupDegraded,
	)

	if dedupReport.HasBlockingCollision() {
		return SuiteResult{
			Dedup:                 dedupReport,
			ShortCircuitedByDedup: true,
		}, nil
	}

	// Clean-rebase verdict cache check by targetPatchID: reuse cached pr-gate
	// and verify verdicts only when changed files have zero overlapping
	// modifications between the cached BaseSHA and the new req.BaseSHA.
	if cachedPRGate, cachedVerify, hit := r.tryPatchIDVerdictReuse(runCtx, checkout, req, dedupReport.TargetPatchID); hit {
		result := SuiteResult{
			PRGate: cachedPRGate,
			Verify: cachedVerify,
			Dedup:  dedupReport,
		}
		if len(checkout.fetchedSiblings) > 0 {
			plan, labels := r.runMergeQueuePlanStage(runCtx, checkout, req, dedupReport)
			result.Dedup.MergeQueuePlan = plan
			result.Dedup.MergeQueueLabels = labels
		}
		return result, nil
	}

	// Stage 2: Deterministic Manvi verification (`dcverify` + range/policy gates).
	verifyReport, rangeRes, mergeBaseSHA := runManviVerifyStage(runCtx, checkout.repoDir, req.BaseSHA, req.HeadSHA, r.DCVerifyBin)

	// Stage 3: Seed the ephemeral checkout from the read-only standalone BaseSHA
	// snapshot cache (if available) so `devmap build` runs incrementally while
	// keeping ReadStore::Plain compatibility with diff-check and breaking-check.
	if r.BuildIndex && r.SnapshotCache != nil {
		_ = r.seedCheckoutFromBaseSnapshot(runCtx, checkout, req, checkout.repoDir)
	}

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
	if gitrev.IsSHA40(mergeBaseSHA) {
		precomputedPath := filepath.Join(checkout.workDir, "precomputed-verify.json")
		handoffBytes, marshalErr := json.Marshal(verify.PrecomputedRangeHandoff{
			BaseSHA:      req.BaseSHA,
			MergeBaseSHA: mergeBaseSHA,
			HeadSHA:      req.HeadSHA,
			GateMode:     "enforce",
			Result:       rangeRes,
		})
		if marshalErr != nil {
			return SuiteResult{
				Verify:    verifyReport,
				Dedup:     dedupReport,
				PRGateErr: fmt.Errorf("marshal precomputed verify handoff: %w", marshalErr),
			}, nil
		}
		if writeErr := os.WriteFile(precomputedPath, handoffBytes, 0o600); writeErr != nil {
			return SuiteResult{
				Verify:    verifyReport,
				Dedup:     dedupReport,
				PRGateErr: fmt.Errorf("write precomputed verify handoff: %w", writeErr),
			}, nil
		}
		args = append(args, "--precomputed-verify-json", precomputedPath)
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

	// Stage 4: Advisory DevMap N-by-N merge-queue planning across target + fetched siblings.
	if len(checkout.fetchedSiblings) > 0 {
		plan, labels := r.runMergeQueuePlanStage(runCtx, checkout, req, dedupReport)
		result.Dedup.MergeQueuePlan = plan
		result.Dedup.MergeQueueLabels = labels
	}
	return result, nil
}

func (r *CLIRunner) runMergeQueuePlanStage(
	ctx context.Context,
	checkout *ephemeralCheckout,
	req RunRequest,
	dedupReport DedupReport,
) (*devmap.MergeQueuePlanReport, map[string]string) {
	labels := make(map[string]string, 1+len(checkout.fetchedSiblings))
	targets := make([]string, 0, 1+len(checkout.fetchedSiblings))

	if req.PullNumber > 0 {
		labels[req.HeadSHA] = fmt.Sprintf("pr-%d", req.PullNumber)
	} else {
		labels[req.HeadSHA] = "merge_group"
	}
	targets = append(targets, req.HeadSHA)

	for _, sib := range checkout.fetchedSiblings {
		if len(targets) >= 1+MaxSiblingFetches {
			break
		}
		if sib.HeadSHA == "" {
			continue
		}
		if _, exists := labels[sib.HeadSHA]; !exists {
			labels[sib.HeadSHA] = fmt.Sprintf("pr-%d", sib.Number)
			targets = append(targets, sib.HeadSHA)
		}
	}

	var externalConflicts []devmap.ExternalConflictPair
	for _, ov := range dedupReport.Overlaps {
		if !ov.HasConflict || ov.HeadSHA == "" || ov.HeadSHA == req.HeadSHA {
			continue
		}
		if _, included := labels[ov.HeadSHA]; !included {
			continue
		}
		externalConflicts = append(externalConflicts, devmap.ExternalConflictPair{
			TargetA: req.HeadSHA,
			TargetB: ov.HeadSHA,
			Source:  "git_merge_tree",
			Paths:   append([]string(nil), ov.ConflictPaths...),
		})
	}

	if strings.TrimSpace(r.DevMapBin) == "" {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "devmap binary not configured; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}
	if checkout == nil || strings.TrimSpace(checkout.workDir) == "" || strings.TrimSpace(checkout.repoDir) == "" || !gitrev.IsSHA40(req.BaseSHA) {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "base worktree prerequisites unavailable; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}

	// Stage 3 indexed `req.HeadSHA` inside `checkout.repoDir`. Create an isolated
	// detached worktree at `req.BaseSHA` inside `checkout.workDir` (deleted
	// automatically by `checkout.cleanup()`) so Stage 4 builds and queries a
	// per-worktree base-commit DevMap store without touching Stage 3's checkout.
	baseWorktreeDir := filepath.Join(checkout.workDir, "base-worktree")
	if _, err := runHardenedGit(ctx, checkout.repoDir, checkout.noAuthGitEnv, "worktree", "add", "--detach", "--force", baseWorktreeDir, req.BaseSHA); err != nil {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "base worktree setup failed; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}
	actualBase, err := runHardenedGit(ctx, baseWorktreeDir, checkout.noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil || actualBase != req.BaseSHA {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "base worktree HEAD verification failed; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}

	client := devmap.New(r.DevMapBin, baseWorktreeDir)
	client.Timeout = 30 * time.Second
	client.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")

	// Try seeding base-worktree from the read-only standalone BaseSHA snapshot
	// cache so Stage 4 skips its second cold `devmap build`.
	snapshotKey, hasSnapshotKey := r.snapshotKeyForBase(ctx, checkout, req)
	seeded := false
	if hasSnapshotKey {
		baseStoreDir := filepath.Dir(devmap.StorePath(baseWorktreeDir))
		if ok, err := r.SnapshotCache.Restore(snapshotKey, baseStoreDir); err == nil && ok {
			archivePath := filepath.Join(baseStoreDir, snapshotArchiveFileName)
			if _, statErr := os.Stat(archivePath); statErr == nil {
				// Rebind the portable snapshot archive to this ephemeral base-worktree
				// so read-only queries (`status`, `merge-queue-plan`) accept the worktree
				// without running `devmap build`.
				_ = r.runDevMapCacheUnpack(ctx, baseWorktreeDir, checkout.baseEnv, archivePath)
				_ = os.Remove(archivePath)
			}
			if st, stErr := client.Status(ctx); stErr == nil && st != nil && st.QueryReady && st.GenerationID > 0 && st.SchemaVersion > 0 && st.SchemaVersion == st.ExpectedSchemaVersion {
				seeded = true
			} else {
				// Fail closed: remove questionable seeded store, evict corrupt
				// entry from cache, and fall back to a cold build.
				_ = forceRemoveAll(baseStoreDir)
				r.SnapshotCache.Invalidate(snapshotKey)
			}
		}
	}

	if !seeded {
		if _, err := client.Build(ctx, defaultBaseIndexBuildTimeout); err != nil {
			return &devmap.MergeQueuePlanReport{
				Status:           "degraded",
				Verified:         false,
				DegradedReason:   "base worktree devmap index build failed; falling back to git merge-tree and FIFO ordering",
				TargetsRequested: len(targets),
			}, labels
		}
		if hasSnapshotKey {
			baseStoreDir := filepath.Dir(devmap.StorePath(baseWorktreeDir))
			archivePath := filepath.Join(baseStoreDir, snapshotArchiveFileName)
			_ = r.runDevMapCachePack(ctx, baseWorktreeDir, checkout.baseEnv, archivePath)
			_ = r.SnapshotCache.Put(snapshotKey, baseStoreDir)
			_ = os.Remove(archivePath)
		}
	}

	plan, err := client.MergeQueuePlan(ctx, targets, devmap.MergeQueuePlanOptions{
		BaseRef:           req.BaseSHA,
		MaxTargets:        1 + MaxSiblingFetches,
		ExternalConflicts: externalConflicts,
	})
	if err != nil {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "devmap merge-queue-plan unavailable; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}
	return plan, labels
}

// RunDedupOnly performs lightweight sibling overlap verification (Stage 1 local
// patch-id/merge-tree + Stage 4 merge-queue planning when siblings exist) while
// skipping Stage 2 (Manvi verify) and Stage 3 (`devcouncil pr-gate`).
func (r *CLIRunner) RunDedupOnly(ctx context.Context, req RunRequest) (DedupReport, error) {
	timeout := r.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	checkout, err := r.prepareCheckout(runCtx, req)
	if err != nil {
		return DedupReport{}, err
	}
	defer checkout.cleanup()

	if r.DevMapBin != "" {
		if err := ensurePathOutside(checkout.repoDir, r.DevMapBin); err != nil {
			return DedupReport{}, err
		}
	}

	inspectedCount := req.InspectedSiblings
	if inspectedCount < len(req.Siblings) {
		inspectedCount = len(req.Siblings)
	}
	dedupReport := runLocalDedupWithDevMap(
		runCtx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		r.DevMapBin,
		req.BaseSHA,
		req.HeadSHA,
		req.BaseRef,
		checkout.fetchedSiblings,
		inspectedCount,
		checkout.dedupDegraded,
	)

	if len(checkout.fetchedSiblings) > 0 && !dedupReport.HasBlockingCollision() {
		plan, labels := r.runMergeQueuePlanStage(runCtx, checkout, req, dedupReport)
		dedupReport.MergeQueuePlan = plan
		dedupReport.MergeQueueLabels = labels
	}
	return dedupReport, nil
}

// ToolVersion returns a deterministic version salt derived from the configured
// tool binaries so binary upgrades invalidate cached verdicts cleanly.
func (r *CLIRunner) ToolVersion() string {
	var parts []string
	for _, pair := range []struct {
		name string
		path string
	}{
		{"devcouncil", r.DevCouncilBin},
		{"devmap", r.DevMapBin},
		{"dcverify", r.DCVerifyBin},
		{"dcredact", r.DCRedactBin},
	} {
		p := strings.TrimSpace(pair.path)
		if p == "" {
			continue
		}
		if info, err := os.Stat(p); err == nil && !info.IsDir() {
			parts = append(parts, fmt.Sprintf("%s:%d:%d", pair.name, info.Size(), info.ModTime().UnixNano()))
		} else {
			parts = append(parts, fmt.Sprintf("%s:%s", pair.name, p))
		}
	}
	if len(parts) == 0 {
		return "clirunner-default"
	}
	return strings.Join(parts, "|")
}

func (r *CLIRunner) devmapIdentity(ctx context.Context, baseEnv []string, workDir string) (string, int, bool) {
	bin := strings.TrimSpace(r.DevMapBin)
	if bin == "" {
		return "", 0, false
	}
	var fileSize, modTime int64
	if info, err := os.Stat(bin); err == nil && !info.IsDir() {
		fileSize = info.Size()
		modTime = info.ModTime().UnixNano()
	}

	r.identityMu.Lock()
	if r.devmapID != nil &&
		r.devmapID.binPath == bin &&
		r.devmapID.fileSize == fileSize &&
		r.devmapID.modTimeUnix == modTime &&
		r.devmapID.schemaVersion > 0 {
		ver, schema := r.devmapID.binaryVersion, r.devmapID.schemaVersion
		r.identityMu.Unlock()
		return ver, schema, true
	}
	r.identityMu.Unlock()

	probeDir := filepath.Join(workDir, "devmap-probe")
	if err := os.MkdirAll(probeDir, 0o700); err != nil {
		return "", 0, false
	}
	defer func() { _ = os.RemoveAll(probeDir) }()

	client := devmap.New(bin, probeDir)
	client.Timeout = 10 * time.Second
	client.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	st, err := client.Status(ctx)
	if err != nil || st == nil || st.ExpectedSchemaVersion <= 0 {
		return "", 0, false
	}
	binVer := strings.TrimSpace(st.BinaryVersion)
	if binVer == "" {
		binVer = "unknown"
	}

	r.identityMu.Lock()
	r.devmapID = &cachedDevMapIdentity{
		binPath:       bin,
		fileSize:      fileSize,
		modTimeUnix:   modTime,
		binaryVersion: binVer,
		schemaVersion: st.ExpectedSchemaVersion,
	}
	r.identityMu.Unlock()
	return binVer, st.ExpectedSchemaVersion, true
}

func (r *CLIRunner) snapshotKeyForBase(ctx context.Context, checkout *ephemeralCheckout, req RunRequest) (SnapshotKey, bool) {
	if r.SnapshotCache == nil || checkout == nil || req.InstallationID <= 0 || !gitrev.IsSHA40(req.BaseSHA) {
		return SnapshotKey{}, false
	}
	binVer, schemaVer, ok := r.devmapIdentity(ctx, checkout.baseEnv, checkout.workDir)
	if !ok {
		return SnapshotKey{}, false
	}
	key := SnapshotKey{
		InstallationID: req.InstallationID,
		Owner:          req.Owner,
		Repo:           req.Repo,
		BaseSHA:        req.BaseSHA,
		DevMapVersion:  binVer,
		SchemaVersion:  schemaVer,
	}
	if !key.valid() {
		return SnapshotKey{}, false
	}
	return key, true
}

func (r *CLIRunner) seedCheckoutFromBaseSnapshot(ctx context.Context, checkout *ephemeralCheckout, req RunRequest, targetRoot string) bool {
	key, ok := r.snapshotKeyForBase(ctx, checkout, req)
	if !ok {
		return false
	}
	dstStoreDir := filepath.Dir(devmap.StorePath(targetRoot))
	seeded, err := r.SnapshotCache.Restore(key, dstStoreDir)
	if err != nil || !seeded {
		return false
	}
	// Remove portable archive copy from Stage 3 checkout so only standalone
	// devmap.sqlite + sidecars remain before incremental `devmap build`.
	_ = os.Remove(filepath.Join(dstStoreDir, snapshotArchiveFileName))
	return true
}

func (r *CLIRunner) runDevMapCachePack(ctx context.Context, worktreeDir string, baseEnv []string, outPath string) error {
	cmd := exec.CommandContext(ctx, r.DevMapBin, "--json", "cache", "pack", "--allow-plaintext", "--out", outPath)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = worktreeDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return errors.New("devmap cache pack timed out")
	}
	return err
}

func (r *CLIRunner) runDevMapCacheUnpack(ctx context.Context, worktreeDir string, baseEnv []string, inPath string) error {
	cmd := exec.CommandContext(ctx, r.DevMapBin, "--json", "cache", "unpack", "--allow-plaintext", "--in", inPath)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = worktreeDir
	cmd.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return errors.New("devmap cache unpack timed out")
	}
	return err
}

func (r *CLIRunner) tryPatchIDVerdictReuse(
	ctx context.Context,
	checkout *ephemeralCheckout,
	req RunRequest,
	targetPatchID string,
) (prgate.Report, VerifyReport, bool) {
	if req.VerdictCache == nil || targetPatchID == "" || strings.TrimSpace(req.BaseRef) == "" {
		return prgate.Report{}, VerifyReport{}, false
	}
	toolVersion := strings.TrimSpace(req.ToolVersion)
	if toolVersion == "" {
		toolVersion = r.ToolVersion()
	}
	cached, ok := req.VerdictCache.GetByPatchID(VerdictPatchKey{
		InstallationID: req.InstallationID,
		Owner:          req.Owner,
		Repo:           req.Repo,
		BaseRef:        req.BaseRef,
		TargetPatchID:  targetPatchID,
		ToolVersion:    toolVersion,
	})
	if !ok || !gitrev.IsSHA40(cached.BaseSHA) || len(cached.ChangedFiles) == 0 {
		return prgate.Report{}, VerifyReport{}, false
	}

	targetBase := req.BaseSHA
	if mb, err := gitMergeBase(ctx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA); err == nil {
		targetBase = mb
	}
	targetFiles, err := gitDiffChangedPaths(ctx, checkout.repoDir, checkout.noAuthGitEnv, targetBase, req.HeadSHA)
	if err != nil || len(targetFiles) == 0 {
		return prgate.Report{}, VerifyReport{}, false
	}
	if !equalStringSlices(targetFiles, cached.ChangedFiles) {
		return prgate.Report{}, VerifyReport{}, false
	}

	// Verify zero overlapping modifications between the cached BaseSHA and the
	// new BaseSHA. Fail closed if git diff cannot inspect cached.BaseSHA..req.BaseSHA.
	if !strings.EqualFold(cached.BaseSHA, req.BaseSHA) {
		baseDiffFiles, diffErr := gitDiffChangedPaths(ctx, checkout.repoDir, checkout.noAuthGitEnv, cached.BaseSHA, req.BaseSHA)
		if diffErr != nil {
			return prgate.Report{}, VerifyReport{}, false
		}
		if hasStringIntersection(targetFiles, baseDiffFiles) {
			return prgate.Report{}, VerifyReport{}, false
		}
	}

	prGate := cached.PRGate
	prGate.BaseSHA = req.BaseSHA
	prGate.HeadSHA = req.HeadSHA
	prGate.MergeBaseSHA = targetBase

	verifyRep := cached.Verify
	verifyRep.BaseSHA = req.BaseSHA
	verifyRep.HeadSHA = req.HeadSHA
	return prGate, verifyRep, true
}

func equalStringSlices(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func hasStringIntersection(a, b []string) bool {
	if len(a) == 0 || len(b) == 0 {
		return false
	}
	set := make(map[string]struct{}, len(a))
	for _, s := range a {
		set[s] = struct{}{}
	}
	for _, s := range b {
		if _, ok := set[s]; ok {
			return true
		}
	}
	return false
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

func uniqueRefs(refs ...string) []string {
	seen := make(map[string]struct{}, len(refs))
	out := make([]string, 0, len(refs))
	for _, ref := range refs {
		if ref == "" {
			continue
		}
		if _, ok := seen[ref]; !ok {
			seen[ref] = struct{}{}
			out = append(out, ref)
		}
	}
	return out
}
