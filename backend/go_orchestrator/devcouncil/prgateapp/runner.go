package prgateapp

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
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
	Owner                 string
	Repo                  string
	CloneURL              string
	InstallToken          string
	BaseRef               string
	BaseSHA               string
	HeadSHA               string
	PullNumber            int
	EventType             string
	Private               bool
	Siblings              []SiblingPR
	InspectedSiblings     int
	DedupDegraded         []string
	LastReviewedSHA       string
	BeforeSHA             string
	PriorCanonicalPatchID string
	PriorFilePatchIDs     map[string]string
	PriorConclusion       string
}

// RunResult carries the parsed PR Gate report alongside canonical patch-id
// digests and incremental/rebase recovery metadata persisted by Server.
type RunResult struct {
	Report           prgate.Report
	CanonicalPatchID string
	FilePatchIDs     map[string]string
	NoOpRebase       bool
	ReviewedFiles    []string
	IncrementalFrom  string
}

// SuiteResult aggregates all three hosted PR Gate verification stages executed
// against a single ephemeral checkout, plus canonical patch-id and incremental
// recovery metadata persisted by Server.
type SuiteResult struct {
	PRGate           prgate.Report
	PRGateErr        error
	Verify           VerifyReport
	Dedup            DedupReport
	CanonicalPatchID string
	FilePatchIDs     map[string]string
	NoOpRebase       bool
	ReviewedFiles    []string
	IncrementalFrom  string
}

// Runner executes `devcouncil pr-gate` against a pull request and returns the
// parsed `devcouncil.pr_gate/v1` report.
type Runner interface {
	Run(ctx context.Context, req RunRequest) (prgate.Report, error)
}

// PatchAwareRunner is an optional Runner extension implemented by CLIRunner
// that computes canonical patch-id digests, skips no-op rebases, and recovers
// changed file subsets across force-pushed rebases.
type PatchAwareRunner interface {
	RunWithState(ctx context.Context, req RunRequest) (RunResult, error)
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
	fetchedSiblings  []SiblingPR
	dedupDegraded    []string
	mergeBaseSHA     string
	allPRFiles       []string
	filePatchIDs     map[string]string
	canonicalPatchID string
	effectiveBaseSHA string
	incrementalFrom  string
	reviewedFiles    []string
	noOpRebase       bool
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

	gitRunBytes := func(env []string, stdin []byte, args ...string) ([]byte, error) {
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
		if len(stdin) > 0 {
			cmd.Stdin = bytes.NewReader(stdin)
		}
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return nil, fmt.Errorf("git %s did not finish within the run's deadline", args[0])
		}
		if err != nil {
			return nil, fmt.Errorf("git %s failed: %w", args[0], err)
		}
		return stdout.Bytes(), nil
	}
	gitRun := func(env []string, args ...string) (string, error) {
		out, err := gitRunBytes(env, nil, args...)
		if err != nil {
			return "", err
		}
		return strings.TrimSpace(string(out)), nil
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
	var mergeBaseSHA string
	for attempt := 0; ; attempt++ {
		mb, mbErr := gitRun(noAuthGitEnv, "merge-base", req.BaseSHA, req.HeadSHA)
		if mbErr == nil && gitrev.IsSHA40(mb) {
			mergeBaseSHA = mb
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

	// Best-effort shallow fetch of LastReviewedSHA and BeforeSHA before
	// purgeAuthFiles(). After a force-push these commits may be unreachable on
	// the remote, so individual fetch errors are non-fatal and fall through to
	// per-file patch-id delta recovery below.
	seenExtra := map[string]bool{
		req.BaseSHA: true,
		req.HeadSHA: true,
	}
	for _, extraSHA := range []string{req.LastReviewedSHA, req.BeforeSHA} {
		if !gitrev.IsSHA40(extraSHA) || seenExtra[extraSHA] {
			continue
		}
		seenExtra[extraSHA] = true
		if _, presentErr := gitRun(noAuthGitEnv, "cat-file", "-e", extraSHA+"^{commit}"); presentErr == nil {
			continue
		}
		_, _ = gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", extraSHA)
	}

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `git merge-tree`, `dcverify`, `devmap`,
	// or `devcouncil pr-gate`.
	purgeAuthFiles()

	listChangedFiles := func(fromSHA, toSHA string) ([]string, error) {
		out, err := gitRun(noAuthGitEnv, "diff", "--name-only", fromSHA+".."+toSHA)
		if err != nil {
			return nil, err
		}
		var files []string
		for _, line := range strings.Split(out, "\n") {
			p := strings.TrimSpace(line)
			if p != "" && gitrev.CheckRepoPath(p) == nil {
				files = append(files, p)
			}
		}
		slices.Sort(files)
		return files, nil
	}

	computePatchID := func(diffBytes []byte) string {
		if len(bytes.TrimSpace(diffBytes)) == 0 {
			return ""
		}
		out, err := gitRunBytes(noAuthGitEnv, diffBytes, "patch-id", "--stable")
		if err != nil {
			return ""
		}
		fields := strings.Fields(string(out))
		if len(fields) == 0 {
			return ""
		}
		return fields[0]
	}

	// Compute PR-level and per-file `git patch-id --stable` digests over
	// merge-base(BaseSHA, HeadSHA)..HeadSHA.
	allPRFiles, _ := listChangedFiles(mergeBaseSHA, req.HeadSHA)
	filePatchIDs := make(map[string]string, len(allPRFiles))
	for _, f := range allPRFiles {
		fileDiff, diffErr := gitRunBytes(noAuthGitEnv, nil, "diff", "--no-ext-diff", "--no-color", "--unified=3", mergeBaseSHA+".."+req.HeadSHA, "--", f)
		if diffErr != nil {
			continue
		}
		pid := computePatchID(fileDiff)
		if pid == "" {
			rawDiff, rawErr := gitRunBytes(noAuthGitEnv, nil, "diff", "--no-ext-diff", "--raw", "--binary", mergeBaseSHA+".."+req.HeadSHA, "--", f)
			if rawErr == nil && len(rawDiff) > 0 {
				sum := sha256.Sum256(rawDiff)
				pid = "raw-sha256:" + hex.EncodeToString(sum[:])
			}
		}
		if pid != "" {
			filePatchIDs[f] = pid
		}
	}

	var canonicalPatchID string
	if len(allPRFiles) > 0 {
		fullDiff, diffErr := gitRunBytes(noAuthGitEnv, nil, "diff", "--no-ext-diff", "--no-color", "--unified=3", mergeBaseSHA+".."+req.HeadSHA)
		if diffErr == nil {
			canonicalPatchID = computePatchID(fullDiff)
		}
		if canonicalPatchID == "" && len(filePatchIDs) > 0 {
			var b strings.Builder
			for _, f := range allPRFiles {
				if pid, ok := filePatchIDs[f]; ok {
					b.WriteString(f)
					b.WriteByte('=')
					b.WriteString(pid)
					b.WriteByte('\n')
				}
			}
			sum := sha256.Sum256([]byte(b.String()))
			canonicalPatchID = "tree-sha256:" + hex.EncodeToString(sum[:])
		}
	}

	// No-op rebase skip: when the PR-level canonical patch digest matches a
	// prior passing review (and per-file digests agree when recorded), skip
	// checkout and `devcouncil pr-gate` entirely.
	if req.PriorConclusion == "success" &&
		req.PriorCanonicalPatchID != "" &&
		canonicalPatchID != "" &&
		canonicalPatchID == req.PriorCanonicalPatchID &&
		(len(req.PriorFilePatchIDs) == 0 || maps.Equal(filePatchIDs, req.PriorFilePatchIDs)) {
		cleanupOnErr = false
		return &ephemeralCheckout{
			workDir:          workDir,
			repoDir:          repoDir,
			baseEnv:          baseEnv,
			noAuthGitEnv:     noAuthGitEnv,
			fetchedSiblings:  fetchedSiblings,
			dedupDegraded:    dedupDegraded,
			mergeBaseSHA:     mergeBaseSHA,
			allPRFiles:       allPRFiles,
			filePatchIDs:     filePatchIDs,
			canonicalPatchID: canonicalPatchID,
			effectiveBaseSHA: req.BaseSHA,
			noOpRebase:       true,
		}, nil
	}

	// Determine incremental or force-push recovered file scope.
	effectiveBaseSHA := req.BaseSHA
	var (
		incrementalFrom string
		reviewedFiles   []string
	)
	if gitrev.IsSHA40(req.LastReviewedSHA) {
		if _, ancErr := gitRun(noAuthGitEnv, "merge-base", "--is-ancestor", req.LastReviewedSHA, req.HeadSHA); ancErr == nil {
			// Normal synchronize push: LastReviewedSHA is an ancestor of HeadSHA.
			if deltaFiles, deltaErr := listChangedFiles(req.LastReviewedSHA, req.HeadSHA); deltaErr == nil {
				incrementalFrom = req.LastReviewedSHA
				if len(deltaFiles) == 0 && req.PriorConclusion == "success" {
					cleanupOnErr = false
					return &ephemeralCheckout{
						workDir:          workDir,
						repoDir:          repoDir,
						baseEnv:          baseEnv,
						noAuthGitEnv:     noAuthGitEnv,
						fetchedSiblings:  fetchedSiblings,
						dedupDegraded:    dedupDegraded,
						mergeBaseSHA:     mergeBaseSHA,
						allPRFiles:       allPRFiles,
						filePatchIDs:     filePatchIDs,
						canonicalPatchID: canonicalPatchID,
						effectiveBaseSHA: req.BaseSHA,
						incrementalFrom:  incrementalFrom,
						noOpRebase:       true,
					}, nil
				}
				if len(deltaFiles) > 0 {
					reviewedFiles = deltaFiles
					effectiveBaseSHA = req.LastReviewedSHA
				}
			}
		} else if len(req.PriorFilePatchIDs) > 0 {
			// Force-push rebase where LastReviewedSHA is unreachable or
			// non-ancestral: compare per-file canonical patch digests to recover
			// the exact subset of semantically changed or added files.
			for _, f := range allPRFiles {
				prior, ok := req.PriorFilePatchIDs[f]
				if !ok || prior != filePatchIDs[f] {
					reviewedFiles = append(reviewedFiles, f)
				}
			}
		}
	}
	if len(reviewedFiles) == 0 {
		reviewedFiles = allPRFiles
	}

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
		workDir:          workDir,
		repoDir:          repoDir,
		baseEnv:          baseEnv,
		noAuthGitEnv:     noAuthGitEnv,
		fetchedSiblings:  fetchedSiblings,
		dedupDegraded:    dedupDegraded,
		mergeBaseSHA:     mergeBaseSHA,
		allPRFiles:       allPRFiles,
		filePatchIDs:     filePatchIDs,
		canonicalPatchID: canonicalPatchID,
		effectiveBaseSHA: effectiveBaseSHA,
		incrementalFrom:  incrementalFrom,
		reviewedFiles:    reviewedFiles,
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

// RunWithState executes the PR Gate workflow and additionally returns the
// computed PR-level and per-file `git patch-id --stable` digests, no-op rebase
// skip status, and incremental/force-push recovered file list.
func (r *CLIRunner) RunWithState(ctx context.Context, req RunRequest) (RunResult, error) {
	res, err := r.RunSuite(ctx, req)
	if err != nil {
		return RunResult{}, err
	}
	if res.PRGateErr != nil {
		return RunResult{}, res.PRGateErr
	}
	return RunResult{
		Report:           res.PRGate,
		CanonicalPatchID: res.CanonicalPatchID,
		FilePatchIDs:     res.FilePatchIDs,
		NoOpRebase:       res.NoOpRebase,
		ReviewedFiles:    res.ReviewedFiles,
		IncrementalFrom:  res.IncrementalFrom,
	}, nil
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

	if checkout.noOpRebase {
		inspectedCount := req.InspectedSiblings
		if inspectedCount < len(req.Siblings) {
			inspectedCount = len(req.Siblings)
		}
		prReport := prgate.Report{
			Schema:       prgate.SchemaVersion,
			Outcome:      prgate.OutcomeSuccess,
			ExitCode:     prgate.ExitPass,
			ShouldPost:   true,
			Mode:         "enforce",
			BaseSHA:      req.BaseSHA,
			HeadSHA:      req.HeadSHA,
			MergeBaseSHA: checkout.mergeBaseSHA,
			Summary:      prgate.SummaryCounts{ChangedFiles: len(checkout.allPRFiles)},
			Blast:        prgate.BlastQualification{Available: true, Complete: true},
		}
		return SuiteResult{
			PRGate: prReport,
			Verify: deriveVerifyReportFromPRGate(req.BaseSHA, req.HeadSHA, prReport),
			Dedup: DedupReport{
				BaseRef:           req.BaseRef,
				BaseSHA:           req.BaseSHA,
				HeadSHA:           req.HeadSHA,
				InspectedSiblings: inspectedCount,
				Degraded:          checkout.dedupDegraded,
			},
			CanonicalPatchID: checkout.canonicalPatchID,
			FilePatchIDs:     checkout.filePatchIDs,
			NoOpRebase:       true,
			IncrementalFrom:  checkout.incrementalFrom,
		}, nil
	}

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
		"--base", checkout.effectiveBaseSHA,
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

	cmdEnv := append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	if len(checkout.reviewedFiles) > 0 && len(checkout.reviewedFiles) < len(checkout.allPRFiles) {
		if scopeJSON, err := json.Marshal(checkout.reviewedFiles); err == nil {
			cmdEnv = append(cmdEnv, "DEVCOUNCIL_SCOPE_FILES="+string(scopeJSON))
		}
	}

	cmd := exec.CommandContext(runCtx, r.DevCouncilBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = checkout.workDir
	cmd.Env = cmdEnv
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)

	result := SuiteResult{
		Verify:           verifyReport,
		Dedup:            dedupReport,
		CanonicalPatchID: checkout.canonicalPatchID,
		FilePatchIDs:     checkout.filePatchIDs,
		ReviewedFiles:    checkout.reviewedFiles,
		IncrementalFrom:  checkout.incrementalFrom,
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
