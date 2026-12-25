package prgateapp

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/pipeline"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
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
	// OnStage, if set, is told which stage the run is starting. It must not
	// block, and it cannot change the result.
	OnStage func(prgate.ProgressStage)
}

func (r RunRequest) enterStage(stage prgate.ProgressStage) {
	if r.OnStage != nil {
		r.OnStage(stage)
	}
}

// PRReviewComment mirrors Manvi's structured serve.PRInlineComment for
// staged inline review delivery (Phase 1 Check Run annotations, Phase 2 PR Reviews).
type PRReviewComment struct {
	Path       string `json:"path"`
	Line       int    `json:"line"`
	Side       string `json:"side,omitempty"`
	Severity   string `json:"severity"`
	Persona    string `json:"persona"`
	Quote      string `json:"quote,omitempty"`
	Category   string `json:"category,omitempty"`
	Confidence string `json:"confidence,omitempty"`
	Body       string `json:"body"`
}

// SuiteResult aggregates all hosted PR Gate verification stages executed
// against a single ephemeral checkout, plus optional Manvi inline review comments.
type SuiteResult struct {
	PRGate                prgate.Report
	PRGateErr             error
	Verify                VerifyReport
	Dedup                 DedupReport
	ExactDiffDigest       string
	BlastComplete         bool
	ImpactedFiles         []string
	TouchedSymbols        []string
	ShortCircuitedByDedup bool
	ReviewSummary         string
	ReviewComments        []PRReviewComment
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
	snapshotFiles []string
}

// CLIRunner shallow-clones (or updates a tenant-isolated warm git mirror and
// attaches an ephemeral detached worktree for) the PR head, base, and bounded
// overlapping sibling commits (treating the checkout strictly as untrusted
// data) and runs the in-process PR gate pipeline, Manvi `dcverify`, and local
// `git patch-id` / `git merge-tree` deduplication.
type CLIRunner struct {
	DevCouncilBin           string
	DevMapBin               string
	DCVerifyBin             string
	DCRedactBin             string
	BuildIndex              bool
	Timeout                 time.Duration
	RebaseGraphCheckTimeout time.Duration
	InitialFetchDepth       int
	MaxFetchDepth           int
	MaxDeepenAttempts       int
	// Cache enables persistent per-repository warm bare git mirrors.
	// BaseSHA DevMap stores are cached separately by SnapshotCache.
	Cache         *RepoCacheManager
	SnapshotCache *SnapshotCache
	// Logger receives structured operational warnings (e.g. seeded checkout
	// cold-build fallbacks). Defaults to slog.Default() when nil.
	Logger *slog.Logger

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

	// devmapBin is CLIRunner.DevMapBin as resolved against this checkout; see
	// devmapFor. Every devmap execution uses it, never the configured value.
	devmapBin string

	// Warm mirror state (nil/empty in legacy ephemeral mode).
	lease     *repoLease
	mirrorDir string

	// Attached auxiliary worktrees created via addAuxiliaryWorktree, tracked
	// so cleanup removes every worktree explicitly before deleting workDir and
	// pruning the bare mirror.
	worktreeMu   sync.Mutex
	auxWorktrees []string
}

var auxWorktreeSeq atomic.Uint64

func uniqueAuxiliaryWorktreeName(prefix string) string {
	seq := auxWorktreeSeq.Add(1)
	var rnd [4]byte
	if _, err := rand.Read(rnd[:]); err == nil {
		return fmt.Sprintf("%s-%d-%s", prefix, seq, hex.EncodeToString(rnd[:]))
	}
	return fmt.Sprintf("%s-%d", prefix, seq)
}

func (c *ephemeralCheckout) addAuxiliaryWorktree(ctx context.Context, prefix, commitSHA string) (string, error) {
	if c == nil || strings.TrimSpace(c.workDir) == "" {
		return "", errors.New("ephemeral checkout workdir is unavailable")
	}
	if !gitrev.IsSHA40(commitSHA) {
		return "", fmt.Errorf("invalid commit SHA %q for auxiliary worktree", commitSHA)
	}
	prefix = strings.TrimSpace(prefix)
	if prefix == "" {
		prefix = "aux-worktree"
	}
	worktreeDir := filepath.Join(c.workDir, uniqueAuxiliaryWorktreeName(prefix))

	var err error
	if c.lease != nil && c.mirrorDir != "" {
		err = c.lease.AddDetachedWorktree(ctx, c.noAuthGitEnv, worktreeDir, commitSHA)
	} else {
		if strings.TrimSpace(c.repoDir) == "" {
			return "", errors.New("ephemeral checkout repoDir is unavailable")
		}
		_, err = runHardenedGit(ctx, c.repoDir, c.noAuthGitEnv, "worktree", "add", "--detach", "--force", worktreeDir, commitSHA)
	}
	if err != nil {
		_ = forceRemoveAll(worktreeDir)
		return "", err
	}

	c.worktreeMu.Lock()
	c.auxWorktrees = append(c.auxWorktrees, worktreeDir)
	c.worktreeMu.Unlock()
	return worktreeDir, nil
}

func (c *ephemeralCheckout) removeAuxiliaryWorktree(ctx context.Context, worktreeDir string) {
	if c == nil || strings.TrimSpace(worktreeDir) == "" {
		return
	}
	if ctx == nil {
		ctx = context.Background()
	}
	cleanCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()

	var removeErr error
	if c.lease != nil && c.mirrorDir != "" {
		removeErr = c.lease.RemoveWorktree(cleanCtx, c.noAuthGitEnv, worktreeDir)
	} else if c.repoDir != "" {
		_, removeErr = runHardenedGit(cleanCtx, c.repoDir, c.noAuthGitEnv, "worktree", "remove", "--force", worktreeDir)
	}
	_ = forceRemoveAll(worktreeDir)
	if removeErr != nil && c.lease != nil && c.mirrorDir != "" {
		_ = c.lease.PruneWorktrees(cleanCtx, c.noAuthGitEnv)
	}

	c.worktreeMu.Lock()
	for i, existing := range c.auxWorktrees {
		if existing == worktreeDir {
			c.auxWorktrees = append(c.auxWorktrees[:i], c.auxWorktrees[i+1:]...)
			break
		}
	}
	c.worktreeMu.Unlock()
}

func (c *ephemeralCheckout) cleanup() {
	if c == nil {
		return
	}
	c.worktreeMu.Lock()
	auxWorktrees := append([]string(nil), c.auxWorktrees...)
	c.auxWorktrees = nil
	c.worktreeMu.Unlock()

	if c.lease != nil && c.mirrorDir != "" {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		for i := len(auxWorktrees) - 1; i >= 0; i-- {
			_ = c.lease.RemoveWorktree(ctx, c.noAuthGitEnv, auxWorktrees[i])
		}
		if c.repoDir != "" {
			_ = c.lease.RemoveWorktree(ctx, c.noAuthGitEnv, c.repoDir)
		}
		cancel()
	} else if c.repoDir != "" && len(auxWorktrees) > 0 {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		for i := len(auxWorktrees) - 1; i >= 0; i-- {
			_, _ = runHardenedGit(ctx, c.repoDir, c.noAuthGitEnv, "worktree", "remove", "--force", auxWorktrees[i])
		}
		cancel()
	}

	if c.workDir != "" {
		_ = forceRemoveAll(c.workDir)
	}

	if c.lease != nil {
		if c.mirrorDir != "" {
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			_ = c.lease.PruneWorktrees(ctx, c.noAuthGitEnv)
			cancel()
		}
		c.lease.Release()
		c.lease = nil
	}
}

// runHardenedGit runs one hardened git command and returns its trimmed stdout.
func runHardenedGit(ctx context.Context, dir string, env []string, args ...string) (string, error) {
	out, err := runHardenedGitBytes(ctx, dir, env, maxGitOutputBytes, args...)
	if err != nil {
		return "", err
	}
	return strings.TrimSpace(string(out)), nil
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
	var (
		lease     *repoLease
		mirrorDir string
	)
	repoDir := filepath.Join(workDir, "repo")
	homeDir := filepath.Join(workDir, "home")
	tmpSubDir := filepath.Join(workDir, "tmp")

	// Build strict allowlist environment — never passes DEVCOUNCIL_WEBHOOK_SECRET,
	// DEVCOUNCIL_RELAY_TOKEN, private key paths, or ambient host credentials.
	baseEnv := allowlistedSubprocessEnv(homeDir, tmpSubDir)
	noAuthGitEnv := append(append([]string(nil), baseEnv...),
		"GIT_TERMINAL_PROMPT=0",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
	)

	defer func() {
		if cleanupOnErr {
			if lease != nil && mirrorDir != "" {
				cleanCtx, cleanCancel := context.WithTimeout(context.Background(), 10*time.Second)
				_ = lease.RemoveWorktree(cleanCtx, noAuthGitEnv, repoDir)
				cleanCancel()
			}
			_ = forceRemoveAll(workDir)
			if lease != nil {
				if mirrorDir != "" {
					cleanCtx, cleanCancel := context.WithTimeout(context.Background(), 10*time.Second)
					_ = lease.PruneWorktrees(cleanCtx, noAuthGitEnv)
					cleanCancel()
				}
				lease.Release()
			}
		}
	}()

	dirsToCreate := []string{homeDir, tmpSubDir}
	if r.Cache == nil {
		dirsToCreate = append(dirsToCreate, repoDir)
	}
	for _, d := range dirsToCreate {
		if err := os.MkdirAll(d, 0o700); err != nil {
			return nil, err
		}
	}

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

	var (
		fetchedSiblings []SiblingPR
		dedupDegraded   []string
	)

	if r.Cache != nil {
		lease, err = r.Cache.AcquireRepo(req.InstallationID, req.Owner, req.Repo)
		if err != nil {
			return nil, err
		}
		mirrorDir = lease.MirrorDir()

		fetchedSiblings, dedupDegraded, err = r.prepareWarmMirrorWorktree(
			runCtx, lease, mirrorDir, repoDir, req,
			fetchEnv, noAuthGitEnv, purgeAuthFiles,
			initialDepth, maxDepth, maxDeepenAttempts,
		)
		if err != nil {
			return nil, err
		}
	} else {
		fetchedSiblings, dedupDegraded, err = r.prepareEphemeralRepo(
			runCtx, repoDir, req,
			fetchEnv, noAuthGitEnv, purgeAuthFiles,
			initialDepth, maxDepth, maxDeepenAttempts,
		)
		if err != nil {
			return nil, err
		}
	}

	actualHead, err := runHardenedGit(runCtx, repoDir, noAuthGitEnv, "rev-parse", "HEAD")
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
		lease:           lease,
		mirrorDir:       mirrorDir,
	}, nil
}

func (r *CLIRunner) prepareWarmMirrorWorktree(
	runCtx context.Context,
	lease *repoLease,
	mirrorDir string,
	repoDir string,
	req RunRequest,
	fetchEnv []string,
	noAuthGitEnv []string,
	purgeAuthFiles func(),
	initialDepth int,
	maxDepth int,
	maxDeepenAttempts int,
) ([]SiblingPR, []string, error) {
	lease.Lock()
	locked := true
	defer func() {
		if locked {
			lease.Unlock()
		}
	}()

	mirrorGit := func(env []string, args ...string) (string, error) {
		return runHardenedGit(runCtx, mirrorDir, env, args...)
	}

	// Initialize bare mirror on first use (or recreate if corrupted).
	needInit := false
	if _, err := os.Stat(filepath.Join(mirrorDir, "HEAD")); err != nil {
		needInit = true
	} else if out, err := mirrorGit(noAuthGitEnv, "rev-parse", "--is-bare-repository"); err != nil || out != "true" {
		_ = os.RemoveAll(mirrorDir)
		needInit = true
	}
	if needInit {
		if err := os.MkdirAll(mirrorDir, 0o700); err != nil {
			return nil, nil, fmt.Errorf("create warm mirror dir: %w", err)
		}
		if _, err := mirrorGit(noAuthGitEnv, "init", "--bare", "--quiet"); err != nil {
			return nil, nil, err
		}
	}

	if _, err := mirrorGit(noAuthGitEnv, "remote", "get-url", "origin"); err == nil {
		if _, err := mirrorGit(noAuthGitEnv, "remote", "set-url", "origin", req.CloneURL); err != nil {
			return nil, nil, err
		}
	} else {
		if _, err := mirrorGit(noAuthGitEnv, "remote", "add", "origin", req.CloneURL); err != nil {
			return nil, nil, err
		}
	}

	shallowPath := filepath.Join(mirrorDir, "shallow")

	// Fetch base + head only if either commit is missing or merge-base does not yet resolve.
	hasBase := commitExists(runCtx, mirrorDir, noAuthGitEnv, req.BaseSHA)
	hasHead := commitExists(runCtx, mirrorDir, noAuthGitEnv, req.HeadSHA)
	if !hasBase || !hasHead {
		if _, err := mirrorGit(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", req.BaseSHA, req.HeadSHA); err != nil {
			return nil, nil, err
		}
	}

	fetchedDepth := initialDepth
	deepenStep := initialDepth
	for attempt := 0; ; attempt++ {
		mb, mbErr := mirrorGit(noAuthGitEnv, "merge-base", req.BaseSHA, req.HeadSHA)
		if mbErr == nil && gitrev.IsSHA40(mb) {
			break
		}
		if runCtx.Err() != nil {
			if mbErr != nil {
				return nil, nil, mbErr
			}
			return nil, nil, runCtx.Err()
		}
		if _, statErr := os.Stat(shallowPath); statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if mbErr != nil {
					return nil, nil, fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", mbErr)
				}
				return nil, nil, fmt.Errorf("git merge-base returned invalid commit SHA %q after fetching full reachable history", mb)
			}
			return nil, nil, fmt.Errorf("stat shallow marker: %w", statErr)
		}
		if attempt >= maxDeepenAttempts || fetchedDepth >= maxDepth {
			if mbErr != nil {
				return nil, nil, fmt.Errorf("git merge-base did not resolve within shallow fetch depth limit (%d): %w", fetchedDepth, mbErr)
			}
			return nil, nil, fmt.Errorf("git merge-base returned invalid commit SHA %q within shallow fetch depth limit (%d)", mb, fetchedDepth)
		}
		step := deepenStep
		if remaining := maxDepth - fetchedDepth; step > remaining {
			step = remaining
		}
		if _, err := mirrorGit(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin", req.BaseSHA, req.HeadSHA); err != nil {
			return nil, nil, err
		}
		fetchedDepth += step
		deepenStep *= 2
	}

	fetchedSiblings, dedupDegraded := fetchSiblingsBounded(
		runCtx, mirrorDir, shallowPath, req,
		fetchEnv, noAuthGitEnv,
		initialDepth, maxDepth, maxDeepenAttempts,
	)

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before attaching any
	// worktree or checking out untrusted tree data.
	purgeAuthFiles()
	lease.Unlock()
	locked = false

	if err := lease.AddDetachedWorktree(runCtx, noAuthGitEnv, repoDir, req.HeadSHA); err != nil {
		return nil, nil, err
	}
	return fetchedSiblings, dedupDegraded, nil
}

func (r *CLIRunner) prepareEphemeralRepo(
	runCtx context.Context,
	repoDir string,
	req RunRequest,
	fetchEnv []string,
	noAuthGitEnv []string,
	purgeAuthFiles func(),
	initialDepth int,
	maxDepth int,
	maxDeepenAttempts int,
) ([]SiblingPR, []string, error) {
	gitRun := func(env []string, args ...string) (string, error) {
		return runHardenedGit(runCtx, repoDir, env, args...)
	}

	if _, err := gitRun(fetchEnv, "init", "--quiet"); err != nil {
		return nil, nil, err
	}
	if _, err := gitRun(fetchEnv, "remote", "add", "origin", req.CloneURL); err != nil {
		return nil, nil, err
	}
	// Avoid --filter=blob:none: partial clones configure a promisor remote that
	// triggers lazy network fetches during checkout and `devcouncil pr-gate`,
	// breaking private repositories after purgeAuthFiles() deletes the token.
	if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", req.BaseSHA, req.HeadSHA); err != nil {
		return nil, nil, err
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
				return nil, nil, mbErr
			}
			return nil, nil, runCtx.Err()
		}
		if _, statErr := os.Stat(shallowPath); statErr != nil {
			if errors.Is(statErr, os.ErrNotExist) {
				if mbErr != nil {
					return nil, nil, fmt.Errorf("git merge-base failed after fetching full reachable history (unrelated histories): %w", mbErr)
				}
				return nil, nil, fmt.Errorf("git merge-base returned invalid commit SHA %q after fetching full reachable history", mb)
			}
			return nil, nil, fmt.Errorf("stat shallow marker: %w", statErr)
		}
		if attempt >= maxDeepenAttempts || fetchedDepth >= maxDepth {
			if mbErr != nil {
				return nil, nil, fmt.Errorf("git merge-base did not resolve within shallow fetch depth limit (%d): %w", fetchedDepth, mbErr)
			}
			return nil, nil, fmt.Errorf("git merge-base returned invalid commit SHA %q within shallow fetch depth limit (%d)", mb, fetchedDepth)
		}
		step := deepenStep
		if remaining := maxDepth - fetchedDepth; step > remaining {
			step = remaining
		}
		if _, err := gitRun(fetchEnv, "fetch", "--no-tags", fmt.Sprintf("--deepen=%d", step), "origin", req.BaseSHA, req.HeadSHA); err != nil {
			return nil, nil, err
		}
		fetchedDepth += step
		deepenStep *= 2
	}

	fetchedSiblings, dedupDegraded := fetchSiblingsBounded(
		runCtx, repoDir, shallowPath, req,
		fetchEnv, noAuthGitEnv,
		initialDepth, maxDepth, maxDeepenAttempts,
	)

	// CRITICAL SECURITY INVARIANT (C3): destroy the installation token and
	// askpass helper IMMEDIATELY after `git fetch` — before checking out
	// untrusted tree data or invoking `git merge-tree`, `dcverify`, `devmap`,
	// or `devcouncil pr-gate`.
	purgeAuthFiles()

	if _, err := gitRun(noAuthGitEnv, "checkout", "--detach", "--force", req.HeadSHA); err != nil {
		return nil, nil, err
	}
	return fetchedSiblings, dedupDegraded, nil
}

func commitExists(ctx context.Context, gitDir string, env []string, sha string) bool {
	if !gitrev.IsSHA40(sha) {
		return false
	}
	_, err := runHardenedGit(ctx, gitDir, env, "cat-file", "-e", sha+"^{commit}")
	return err == nil
}

func fetchSiblingsBounded(
	runCtx context.Context,
	gitDir string,
	shallowPath string,
	req RunRequest,
	fetchEnv []string,
	noAuthGitEnv []string,
	initialDepth int,
	maxDepth int,
	maxDeepenAttempts int,
) ([]SiblingPR, []string) {
	gitRun := func(env []string, args ...string) (string, error) {
		return runHardenedGit(runCtx, gitDir, env, args...)
	}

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

		needFetch := !commitExists(runCtx, gitDir, noAuthGitEnv, sib.HeadSHA) ||
			(sibBaseRef != sib.HeadSHA && !commitExists(runCtx, gitDir, noAuthGitEnv, sibBaseRef))
		if needFetch {
			fetchArgs := []string{"fetch", "--no-tags", fmt.Sprintf("--depth=%d", initialDepth), "origin", sib.HeadSHA}
			if sibBaseRef != sib.HeadSHA && sibBaseRef != req.BaseSHA && sibBaseRef != req.HeadSHA {
				fetchArgs = append(fetchArgs, sibBaseRef)
			}
			if _, err := gitRun(fetchEnv, fetchArgs...); err != nil {
				dedupDegraded = append(dedupDegraded, fmt.Sprintf("sibling_fetch_failed_pr_%d", sib.Number))
				continue
			}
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
	return fetchedSiblings, dedupAndSortStrings(dedupDegraded)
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
// `git merge-tree`, `dcverify`, or `devmap` runs.
func (r *CLIRunner) RunSuite(ctx context.Context, req RunRequest) (SuiteResult, error) {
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

	// Resolve every pinned tool binary to an absolute path outside the untrusted
	// checkout. Only the resolved paths are executed below. DevCouncilBin is
	// deprecated and never executed, so a stale value must not stop the gate.
	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return SuiteResult{}, err
	}
	dcverifyBin, err := resolveToolOutside(checkout.repoDir, r.DCVerifyBin)
	if err != nil {
		return SuiteResult{}, err
	}
	dcredactBin, err := resolveToolOutside(checkout.repoDir, r.DCRedactBin)
	if err != nil {
		return SuiteResult{}, err
	}

	// Stage 1: Local pre-CI PR deduplication & 3-way merge-tree collision check.
	req.enterStage(prgate.StageDuplicates)
	inspectedCount := req.InspectedSiblings
	if inspectedCount < len(req.Siblings) {
		inspectedCount = len(req.Siblings)
	}
	dedupReport := runLocalDedupWithDevMap(
		runCtx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		devmapBin,
		req.BaseSHA,
		req.HeadSHA,
		req.BaseRef,
		checkout.fetchedSiblings,
		inspectedCount,
		checkout.dedupDegraded,
	)

	// Short-circuit immediately on Stage 1 blocking collisions (duplicate patch
	// or 3-way merge conflict) without running dcverify, HeadSHA DevMap build,
	// or Stage 4 base-worktree DevMap build.
	if dedupReport.HasBlockingCollision() {
		return SuiteResult{
			ShortCircuitedByDedup: true,
			Dedup:                 dedupReport,
			PRGate: prgate.Report{
				Schema:   prgate.SchemaVersion,
				Outcome:  prgate.OutcomeFailure,
				ExitCode: prgate.ExitFail,
				Mode:     "enforce",
				BaseSHA:  req.BaseSHA,
				HeadSHA:  req.HeadSHA,
			},
			Verify: VerifyReport{
				BaseSHA:  req.BaseSHA,
				HeadSHA:  req.HeadSHA,
				Verdict:  VerifyVerdictFailed,
				Passed:   false,
				Degraded: []string{"stage1_dedup_collision"},
			},
		}, nil
	}

	// Clean-rebase verdict cache check by exact whitespace-sensitive diff digest:
	// reuse cached pr-gate and verify verdicts only when the exact diff matches,
	// Blast was complete, no policy/CI/build/manifest files changed on the base
	// branch, and the req.BaseSHA DevMap graph confirms zero dependency edges
	// between base-branch edits and the PR's changed/impacted scope.
	targetBase := req.BaseSHA
	hasMergeBase := false
	if mb, err := gitMergeBase(runCtx, checkout.repoDir, checkout.noAuthGitEnv, req.BaseSHA, req.HeadSHA); err == nil {
		targetBase = mb
		hasMergeBase = true
	}
	var diffDigest string
	if hasMergeBase {
		if digest, err := computeExactDiffDigest(runCtx, checkout.repoDir, checkout.noAuthGitEnv, targetBase, req.HeadSHA); err == nil {
			diffDigest = digest
		}
	}
	if cachedPRGate, cachedVerify, cachedVerdict, hit := r.tryPatchIDVerdictReuse(runCtx, checkout, req, targetBase, diffDigest); hit {
		result := SuiteResult{
			PRGate:          cachedPRGate,
			Verify:          cachedVerify,
			Dedup:           dedupReport,
			ExactDiffDigest: diffDigest,
			BlastComplete:   cachedVerdict.BlastComplete,
			ImpactedFiles:   append([]string(nil), cachedVerdict.ImpactedFiles...),
			TouchedSymbols:  append([]string(nil), cachedVerdict.TouchedSymbols...),
		}
		if len(checkout.fetchedSiblings) > 0 {
			plan, labels := r.runMergeQueuePlanStage(runCtx, checkout, req, dedupReport)
			result.Dedup.MergeQueuePlan = plan
			result.Dedup.MergeQueueLabels = labels
		}
		return result, nil
	}

	// Seed the ephemeral checkout from the read-only BaseSHA snapshot cache
	// (if available) so the pipeline's `devmap build` runs incrementally.
	seeded := false
	if r.BuildIndex && r.SnapshotCache != nil {
		seeded = r.seedCheckoutFromBaseSnapshot(runCtx, checkout, req, checkout.repoDir)
	}

	// Stages 2 & 3 unified: Run the shared in-process PR gate pipeline once
	// (`merge-base`, `verify.CollectRangeState`, `verify.RunRange` with
	// `dcverify`, and DevMap build + `PRGateBundle`).
	childEnv := append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")
	pipeRes := pipeline.Run(runCtx, pipeline.Options{
		Root:             checkout.repoDir,
		BaseSHA:          req.BaseSHA,
		HeadSHA:          req.HeadSHA,
		Mode:             "enforce",
		DevMapBin:        devmapBin,
		DCVerifyBin:      dcverifyBin,
		DCRedactBin:      dcredactBin,
		BuildIndex:       r.BuildIndex,
		Timeout:          timeout,
		Env:              childEnv,
		AccessProvenance: true,
		CheckCollisions:  true,
		OnStage:          req.OnStage,
	})
	if seeded {
		r.warnIfSeededColdBuild(req, pipeRes.BuildReport)
	}

	result := SuiteResult{
		Dedup: dedupReport,
	}
	// A run cut off at its deadline is not a verdict.
	if runCtx.Err() != nil {
		result.PRGateErr = fmt.Errorf("devcouncil pr-gate did not finish within %s", timeout)
		result.Verify = VerifyReport{
			BaseSHA:  req.BaseSHA,
			HeadSHA:  req.HeadSHA,
			Verdict:  VerifyVerdictDegraded,
			Passed:   false,
			Degraded: []string{"timeout"},
		}
		return result, nil
	}

	result.PRGate = pipeRes.Report
	result.Verify = deriveVerifyReportFromRange(req.BaseSHA, req.HeadSHA, pipeRes.Range, pipeRes.RangeGitErr)
	result.ExactDiffDigest = diffDigest
	if pipeRes.Report.Blast.Complete && !pipeRes.Report.Blast.Error && len(pipeRes.Report.Blast.Degraded) == 0 &&
		pipeRes.Blast != nil && pipeRes.Blast.Complete && pipeRes.Blast.Truncation == nil && len(pipeRes.Blast.Unavailable) == 0 && len(pipeRes.Blast.Unattributed) == 0 {
		result.BlastComplete = true
		result.ImpactedFiles = extractBlastImpactedFiles(pipeRes.Blast, pipeRes.Report.Blast.AffectedTests)
		result.TouchedSymbols = extractBlastTouchedSymbols(pipeRes.Blast)
	}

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

	// Create an isolated detached worktree at `req.BaseSHA` inside
	// `checkout.workDir` (tracked and removed automatically by `checkout.cleanup()`),
	// restoring its BaseSHA DevMap store from SnapshotCache when available.
	baseWorktreeDir, err := checkout.addAuxiliaryWorktree(ctx, "base-worktree", req.BaseSHA)
	if err != nil {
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

	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return &devmap.MergeQueuePlanReport{
			Status:           "degraded",
			Verified:         false,
			DegradedReason:   "devmap binary refused; falling back to git merge-tree and FIFO ordering",
			TargetsRequested: len(targets),
		}, labels
	}
	client := devmap.New(devmapBin, baseWorktreeDir)
	client.Timeout = 30 * time.Second
	client.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")

	// Try seeding base-worktree from the read-only standalone BaseSHA snapshot
	// cache so Stage 4 skips its second cold `devmap build`.
	snapshotKey, snapshotFiles, hasSnapshotKey := r.snapshotKeyAndFilesForBase(ctx, checkout, req)
	seeded := false
	if hasSnapshotKey {
		baseStoreDir := filepath.Dir(devmap.StorePath(baseWorktreeDir))
		if ok, err := r.SnapshotCache.Restore(snapshotKey, baseStoreDir); err == nil && ok {
			archivePath := filepath.Join(baseStoreDir, snapshotArchiveFileName)
			if _, statErr := os.Stat(archivePath); statErr == nil {
				// Rebind the portable snapshot archive to this ephemeral base-worktree
				// so read-only queries (`status`, `merge-queue-plan`) accept the worktree
				// without running `devmap build`.
				_ = runDevMapCacheUnpack(ctx, devmapBin, baseWorktreeDir, checkout.baseEnv, archivePath)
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
			_ = runDevMapCachePack(ctx, devmapBin, baseWorktreeDir, checkout.baseEnv, archivePath)
			_ = r.SnapshotCache.Put(snapshotKey, baseStoreDir, resolveSnapshotFiles(snapshotFiles)...)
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

	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return DedupReport{}, err
	}

	req.enterStage(prgate.StageDuplicates)
	inspectedCount := req.InspectedSiblings
	if inspectedCount < len(req.Siblings) {
		inspectedCount = len(req.Siblings)
	}
	dedupReport := runLocalDedupWithDevMap(
		runCtx,
		checkout.repoDir,
		checkout.noAuthGitEnv,
		devmapBin,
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

func (r *CLIRunner) logger() *slog.Logger {
	if r != nil && r.Logger != nil {
		return r.Logger
	}
	return slog.Default()
}

func (r *CLIRunner) warnIfSeededColdBuild(req RunRequest, report *devmap.BuildReport) {
	if report == nil || report.Unchanged() {
		return
	}
	deltaUsed, _ := report.Stats["delta_index_used"].(bool)
	if deltaUsed {
		return
	}
	incAnalysis, _ := report.Stats["incremental_analysis"].(bool)
	filesResolved, _ := report.Stat("files_resolved")
	filesIndexed, _ := report.Stat("files_indexed")
	r.logger().Warn(
		"seeded checkout fell back to cold devmap build",
		"owner", req.Owner,
		"repo", req.Repo,
		"base_sha", req.BaseSHA,
		"head_sha", req.HeadSHA,
		"delta_index_used", deltaUsed,
		"incremental_analysis", incAnalysis,
		"files_resolved", filesResolved,
		"files_indexed", filesIndexed,
	)
}

func resolveSnapshotFiles(declared []string) []string {
	if len(declared) > 0 {
		return append([]string(nil), declared...)
	}
	return repocache.DefaultSnapshotFiles()
}

// devmapIdentity probes bin, a path devmapFor resolved, for its version and
// store schema.
func (r *CLIRunner) devmapIdentity(ctx context.Context, bin string, baseEnv []string, workDir string) (string, int, bool) {
	binVer, schemaVer, _, ok := r.devmapIdentityWithSnapshotFiles(ctx, bin, baseEnv, workDir)
	return binVer, schemaVer, ok
}

// devmapIdentityWithSnapshotFiles is devmapIdentity plus the snapshot files
// that binary's status manifest declares.
func (r *CLIRunner) devmapIdentityWithSnapshotFiles(ctx context.Context, bin string, baseEnv []string, workDir string) (string, int, []string, bool) {
	if bin == "" {
		return "", 0, nil, false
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
		files := append([]string(nil), r.devmapID.snapshotFiles...)
		r.identityMu.Unlock()
		return ver, schema, files, true
	}
	r.identityMu.Unlock()

	probeDir := filepath.Join(workDir, "devmap-probe")
	if err := os.MkdirAll(probeDir, 0o700); err != nil {
		return "", 0, nil, false
	}
	defer func() { _ = os.RemoveAll(probeDir) }()

	client := devmap.New(bin, probeDir)
	client.Timeout = 10 * time.Second
	client.Env = append(append([]string(nil), baseEnv...), "GOTOOLCHAIN=local")
	st, err := client.Status(ctx)
	if err != nil || st == nil || st.ExpectedSchemaVersion <= 0 {
		return "", 0, nil, false
	}
	binVer := strings.TrimSpace(st.BinaryVersion)
	if binVer == "" {
		binVer = "unknown"
	}
	snapshotFiles := append([]string(nil), st.SnapshotFiles...)

	r.identityMu.Lock()
	r.devmapID = &cachedDevMapIdentity{
		binPath:       bin,
		fileSize:      fileSize,
		modTimeUnix:   modTime,
		binaryVersion: binVer,
		schemaVersion: st.ExpectedSchemaVersion,
		snapshotFiles: snapshotFiles,
	}
	r.identityMu.Unlock()
	return binVer, st.ExpectedSchemaVersion, append([]string(nil), snapshotFiles...), true
}

func (r *CLIRunner) snapshotKeyForBase(ctx context.Context, checkout *ephemeralCheckout, req RunRequest) (SnapshotKey, bool) {
	key, _, ok := r.snapshotKeyAndFilesForBase(ctx, checkout, req)
	return key, ok
}

func (r *CLIRunner) snapshotKeyAndFilesForBase(ctx context.Context, checkout *ephemeralCheckout, req RunRequest) (SnapshotKey, []string, bool) {
	if r.SnapshotCache == nil || checkout == nil || req.InstallationID <= 0 || !gitrev.IsSHA40(req.BaseSHA) {
		return SnapshotKey{}, nil, false
	}
	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return SnapshotKey{}, nil, false
	}
	binVer, schemaVer, snapshotFiles, ok := r.devmapIdentityWithSnapshotFiles(ctx, devmapBin, checkout.baseEnv, checkout.workDir)
	if !ok {
		return SnapshotKey{}, nil, false
	}
	key := SnapshotKey{
		InstallationID: req.InstallationID,
		Owner:          req.Owner,
		Repo:           req.Repo,
		BaseSHA:        req.BaseSHA,
		DevMapVersion:  binVer,
		SchemaVersion:  schemaVer,
	}
	if !key.Valid() {
		return SnapshotKey{}, nil, false
	}
	return key, snapshotFiles, true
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
	// Remove portable archive copy and any stale external `resolution-delta-*`
	// sidecar directories from the Stage 3 checkout so `devmap.sqlite` (which
	// carries its own `delta_resolution_meta` and `delta_file_state` tables)
	// drives the incremental `devmap build` directly.
	_ = os.Remove(filepath.Join(dstStoreDir, snapshotArchiveFileName))
	if entries, readErr := os.ReadDir(dstStoreDir); readErr == nil {
		for _, entry := range entries {
			if entry.IsDir() && strings.HasPrefix(entry.Name(), "resolution-delta-") {
				_ = os.RemoveAll(filepath.Join(dstStoreDir, entry.Name()))
			}
		}
	}
	return true
}

func runDevMapCachePack(ctx context.Context, devmapBin, worktreeDir string, baseEnv []string, outPath string) error {
	cmd := exec.CommandContext(ctx, devmapBin, "--json", "cache", "pack", "--allow-plaintext", "--out", outPath)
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

func runDevMapCacheUnpack(ctx context.Context, devmapBin, worktreeDir string, baseEnv []string, inPath string) error {
	cmd := exec.CommandContext(ctx, devmapBin, "--json", "cache", "unpack", "--allow-plaintext", "--allow-foreign-repo", "--require-git-head", "--in", inPath)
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

const (
	// maxRebaseDevMapBaseDiffFiles caps how many base-branch changed files are
	// queried against the DevMap graph before failing closed to a fresh run.
	maxRebaseDevMapBaseDiffFiles = 64
	// rebaseDevMapNeighborsChunkSize matches devmap neighbors' 16-target limit.
	rebaseDevMapNeighborsChunkSize = 16
	// rebaseDevMapNeighborsDepth bounds multi-hop edge traversal in neighbors.
	rebaseDevMapNeighborsDepth = 3
	// defaultRebaseDevMapCheckTimeout bounds rebase dependency-graph validation
	// so a slow devmap invocation falls back cleanly without exhausting CLIRunner.Timeout.
	defaultRebaseDevMapCheckTimeout = 15 * time.Second
)

// baseDriftRange is a base-branch tree range that must be proven disjoint from
// a PR before its cached verdict is reused. files lists the paths it changes.
type baseDriftRange struct {
	from, to string
	files    []string
}

func (r *CLIRunner) tryPatchIDVerdictReuse(
	ctx context.Context,
	checkout *ephemeralCheckout,
	req RunRequest,
	targetBase string,
	diffDigest string,
) (prgate.Report, VerifyReport, CachedVerdict, bool) {
	if req.VerdictCache == nil || diffDigest == "" || strings.TrimSpace(req.BaseRef) == "" || !gitrev.IsSHA40(targetBase) {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}
	toolVersion := strings.TrimSpace(req.ToolVersion)
	if toolVersion == "" {
		toolVersion = r.ToolVersion()
	}
	cached, ok := req.VerdictCache.GetByPatchID(VerdictPatchKey{
		InstallationID:  req.InstallationID,
		Owner:           req.Owner,
		Repo:            req.Repo,
		BaseRef:         req.BaseRef,
		ExactDiffDigest: diffDigest,
		ToolVersion:     toolVersion,
	})
	if !ok || !gitrev.IsSHA40(cached.BaseSHA) || len(cached.ChangedFiles) == 0 {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}
	// Fail closed whenever the cached verdict lacked a complete, non-degraded
	// DevMap blast report.
	if !cached.BlastComplete || !cached.PRGate.Blast.Complete || cached.PRGate.Blast.Error || len(cached.PRGate.Blast.Degraded) > 0 {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}

	// Without the merge-base the cached run was evaluated against, fork-point
	// drift cannot be checked.
	cachedMergeBase := cached.PRGate.MergeBaseSHA
	if !gitrev.IsSHA40(cachedMergeBase) {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}

	targetFiles, err := gitDiffChangedPathsStrict(ctx, checkout.repoDir, checkout.noAuthGitEnv, targetBase, req.HeadSHA)
	if err != nil || len(targetFiles) == 0 {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}
	if !equalStringSlices(targetFiles, cached.ChangedFiles) {
		return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
	}

	// Verify every base-branch edit the cached verdict has not accounted for.
	// Two tree ranges matter:
	//
	//   - cached.BaseSHA..req.BaseSHA: the base branch moved since the cached run.
	//   - cached merge-base..targetBase: the PR's fork point moved. The cached
	//     run evaluated a head tree that did not contain these commits, even when
	//     they were already on the base branch at the time, so a PR that was
	//     behind its base and is then rebased needs them checked too.
	//
	// Fail closed on git diff errors, paths rejected by gitrev.CheckRepoPath,
	// policy/CI/build/dependency manifest edits, overlap with changed or impacted
	// files, missing/incomplete DevMap base snapshots, unindexed base-diff files,
	// or any DevMap dependency edge connecting base-diff files to the PR's
	// changed/impacted scope or symbols.
	driftRanges := []baseDriftRange{{from: cached.BaseSHA, to: req.BaseSHA}}
	if cachedMergeBase != cached.BaseSHA || targetBase != req.BaseSHA {
		driftRanges = append(driftRanges, baseDriftRange{from: cachedMergeBase, to: targetBase})
	}
	prScopeFiles := make([]string, 0, len(cached.ChangedFiles)+len(cached.ImpactedFiles)+len(cached.PRGate.Blast.AffectedTests))
	prScopeFiles = append(prScopeFiles, cached.ChangedFiles...)
	prScopeFiles = append(prScopeFiles, cached.ImpactedFiles...)
	for _, t := range cached.PRGate.Blast.AffectedTests {
		if p := normalizeRepoPath(t); p != "" {
			prScopeFiles = append(prScopeFiles, p)
		}
	}
	prScopeFiles = dedupAndSortStrings(prScopeFiles)

	// Run the cheap path checks on every range before any DevMap query.
	for i := range driftRanges {
		drift := &driftRanges[i]
		if drift.from == drift.to {
			continue
		}
		files, diffErr := gitDiffChangedPathsStrict(ctx, checkout.repoDir, checkout.noAuthGitEnv, drift.from, drift.to)
		if diffErr != nil {
			return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
		}
		// The DevMap check reads the graph at req.BaseSHA, so it cannot vouch for
		// a range that ends at any other tree.
		if len(files) > 0 && drift.to != req.BaseSHA {
			return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
		}
		for _, p := range files {
			if isRebaseInvalidatingBasePath(p) {
				return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
			}
		}
		if hasStringIntersection(prScopeFiles, files) {
			return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
		}
		drift.files = files
	}
	for _, drift := range driftRanges {
		if len(drift.files) == 0 {
			continue
		}
		if !r.verifyBaseDriftDisjointWithDevMap(ctx, checkout, req, drift.from, drift.files, prScopeFiles, cached.TouchedSymbols) {
			return prgate.Report{}, VerifyReport{}, CachedVerdict{}, false
		}
	}

	prGate := cached.PRGate
	prGate.BaseSHA = req.BaseSHA
	prGate.HeadSHA = req.HeadSHA
	prGate.MergeBaseSHA = targetBase
	if prGate.Blast.HeadSHA != "" {
		prGate.Blast.HeadSHA = req.HeadSHA
	}

	verifyRep := cached.Verify
	verifyRep.BaseSHA = req.BaseSHA
	verifyRep.HeadSHA = req.HeadSHA
	return prGate, verifyRep, cached, true
}

// verifyBaseDriftDisjointWithDevMap reports whether the DevMap graph at
// req.BaseSHA proves that baseDiffFiles, the paths changed in
// driftFromSHA..req.BaseSHA, have no dependency edge to the PR's scope.
func (r *CLIRunner) verifyBaseDriftDisjointWithDevMap(
	ctx context.Context,
	checkout *ephemeralCheckout,
	req RunRequest,
	driftFromSHA string,
	baseDiffFiles []string,
	prScopeFiles []string,
	prTouchedSymbols []string,
) bool {
	if len(baseDiffFiles) == 0 {
		return true
	}
	if len(baseDiffFiles) > maxRebaseDevMapBaseDiffFiles {
		return false
	}
	if r.SnapshotCache == nil || strings.TrimSpace(r.DevMapBin) == "" || checkout == nil || strings.TrimSpace(checkout.workDir) == "" || strings.TrimSpace(checkout.repoDir) == "" {
		return false
	}
	if !gitrev.IsSHA40(req.BaseSHA) || !gitrev.IsSHA40(driftFromSHA) {
		return false
	}

	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return false
	}

	checkTimeout := r.RebaseGraphCheckTimeout
	if checkTimeout <= 0 {
		checkTimeout = defaultRebaseDevMapCheckTimeout
	}
	checkCtx, cancel := context.WithTimeout(ctx, checkTimeout)
	defer cancel()

	snapshotKey, hasSnapshotKey := r.snapshotKeyForBase(checkCtx, checkout, req)
	if !hasSnapshotKey {
		return false
	}
	// Never build a new req.BaseSHA snapshot solely to decide cache eligibility.
	if _, exists := r.SnapshotCache.SnapshotDir(snapshotKey); !exists {
		return false
	}

	baseWorktreeDir, err := checkout.addAuxiliaryWorktree(checkCtx, "reuse-base-worktree", req.BaseSHA)
	if err != nil {
		return false
	}
	defer checkout.removeAuxiliaryWorktree(context.Background(), baseWorktreeDir)

	actualBase, err := runHardenedGit(checkCtx, baseWorktreeDir, checkout.noAuthGitEnv, "rev-parse", "HEAD")
	if err != nil || !strings.EqualFold(actualBase, req.BaseSHA) {
		return false
	}

	baseStoreDir := filepath.Dir(devmap.StorePath(baseWorktreeDir))
	restored, restoreErr := r.SnapshotCache.Restore(snapshotKey, baseStoreDir)
	if restoreErr != nil || !restored {
		return false
	}
	archivePath := filepath.Join(baseStoreDir, snapshotArchiveFileName)
	if _, statErr := os.Stat(archivePath); statErr == nil {
		if unpackErr := runDevMapCacheUnpack(checkCtx, devmapBin, baseWorktreeDir, checkout.baseEnv, archivePath); unpackErr != nil {
			return false
		}
		_ = os.Remove(archivePath)
	}

	client := devmap.New(devmapBin, baseWorktreeDir)
	client.Timeout = checkTimeout
	client.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")

	st, stErr := client.Status(checkCtx)
	if stErr != nil || st == nil || !st.QueryReady || !st.ReaderReady || st.GenerationID <= 0 || st.NodeCount <= 0 || st.SchemaVersion <= 0 || st.SchemaVersion != st.ExpectedSchemaVersion {
		_ = forceRemoveAll(baseStoreDir)
		r.SnapshotCache.Invalidate(snapshotKey)
		return false
	}
	if !st.IsFresh || (st.DegradedReason != nil && strings.TrimSpace(*st.DegradedReason) != "") || st.PendingCount > 0 || st.Quarantined > 0 {
		return false
	}
	if hasSnapshotCoverageGap(st.CoverageGaps, baseDiffFiles, prScopeFiles) {
		return false
	}

	prFileSet := make(map[string]struct{}, len(prScopeFiles))
	for _, f := range prScopeFiles {
		prFileSet[normalizeRepoPath(f)] = struct{}{}
	}
	prSymbolSet := make(map[string]struct{}, len(prTouchedSymbols))
	for _, s := range prTouchedSymbols {
		if trimmed := strings.TrimSpace(s); trimmed != "" {
			prSymbolSet[trimmed] = struct{}{}
		}
	}

	// Verify completeness, indexing coverage, and inbound callers of all
	// base-branch changes in driftFromSHA..req.BaseSHA.
	baseBlast, blastErr := client.Blast(checkCtx, driftFromSHA)
	if blastErr != nil || !isBaseBlastDisjointFromPR(baseBlast, req.BaseSHA, baseDiffFiles, prFileSet, prSymbolSet) {
		return false
	}

	// Query outbound and inbound dependency edges for every base-diff file at
	// req.BaseSHA to detect new callers/imports targeting the PR's changed or
	// impacted files/symbols (e.g. caller.py importing and calling auth.py).
	for start := 0; start < len(baseDiffFiles); start += rebaseDevMapNeighborsChunkSize {
		end := start + rebaseDevMapNeighborsChunkSize
		if end > len(baseDiffFiles) {
			end = len(baseDiffFiles)
		}
		chunk := baseDiffFiles[start:end]
		neighbors, nErr := client.Neighbors(checkCtx, rebaseDevMapNeighborsDepth, chunk...)
		if nErr != nil || !neighbors.Clean() || len(neighbors.Items) != len(chunk) {
			return false
		}
		for _, entry := range neighbors.Items {
			if entry.Callers.Hidden > 0 || entry.Callees.Hidden > 0 ||
				entry.Callers.WalkIncomplete != "" || entry.Callees.WalkIncomplete != "" {
				return false
			}
			for _, edge := range entry.Callers.Items {
				if edgeTouchesPRScope(edge, prFileSet, prSymbolSet) {
					return false
				}
			}
			for _, edge := range entry.Callees.Items {
				if edgeTouchesPRScope(edge, prFileSet, prSymbolSet) {
					return false
				}
			}
		}
	}
	return true
}

// isBaseBlastDisjointFromPR validates a `devmap blast --since <driftFromSHA>`
// result for rebase verdict reuse, failing closed whenever the blast is
// incomplete or cut, has any Unavailable or Unattributed entries, misses any
// base-diff file, or intersects the cached PR file/symbol footprint.
func isBaseBlastDisjointFromPR(
	baseBlast *devmap.Blast,
	expectedHeadSHA string,
	baseDiffFiles []string,
	prFileSet map[string]struct{},
	prSymbolSet map[string]struct{},
) bool {
	if baseBlast == nil || !strings.EqualFold(baseBlast.Head(), expectedHeadSHA) {
		return false
	}
	if !baseBlast.Complete || baseBlast.Truncation != nil || len(baseBlast.Unavailable) > 0 || len(baseBlast.Unattributed) > 0 {
		return false
	}
	blastChanged := make(map[string]struct{}, len(baseBlast.ChangedFiles))
	for _, f := range baseBlast.ChangedFiles {
		norm := normalizeRepoPath(f.Path)
		blastChanged[norm] = struct{}{}
		if _, hit := prFileSet[norm]; hit {
			return false
		}
	}
	for _, p := range baseDiffFiles {
		if _, ok := blastChanged[normalizeRepoPath(p)]; !ok {
			return false
		}
	}
	for _, seed := range baseBlast.Seeds {
		if _, hit := prFileSet[normalizeRepoPath(seed.FilePath)]; hit {
			return false
		}
		if _, hit := prSymbolSet[strings.TrimSpace(seed.QualifiedName)]; hit {
			return false
		}
	}
	for _, imp := range baseBlast.Impacted {
		if _, hit := prFileSet[normalizeRepoPath(imp.FilePath)]; hit {
			return false
		}
		if _, hit := prSymbolSet[strings.TrimSpace(imp.QualifiedName)]; hit {
			return false
		}
	}
	for _, t := range baseBlast.Tests {
		if _, hit := prFileSet[normalizeRepoPath(t.Path)]; hit {
			return false
		}
	}
	return true
}

func edgeTouchesPRScope(edge devmap.Edge, prFileSet, prSymbolSet map[string]struct{}) bool {
	if edge.SourceFile != "" {
		if _, hit := prFileSet[normalizeRepoPath(edge.SourceFile)]; hit {
			return true
		}
	}
	if edge.TargetFile != "" {
		if _, hit := prFileSet[normalizeRepoPath(edge.TargetFile)]; hit {
			return true
		}
	}
	if edge.SourceSymbol != "" {
		if _, hit := prSymbolSet[strings.TrimSpace(edge.SourceSymbol)]; hit {
			return true
		}
	}
	if edge.TargetSymbol != "" {
		if _, hit := prSymbolSet[strings.TrimSpace(edge.TargetSymbol)]; hit {
			return true
		}
	}
	return false
}

func hasSnapshotCoverageGap(coverageGaps map[string]any, baseDiffFiles, prScopeFiles []string) bool {
	if len(coverageGaps) == 0 {
		return false
	}
	// Global hard coverage gaps always indicate an incomplete snapshot.
	for _, key := range []string{"discovery_refused", "parse_failed", "partial_parse", "over_limit", "resolution_budget"} {
		if total, _, _ := coverageGapEntry(coverageGaps[key]); total > 0 {
			return true
		}
	}
	// Language/file-specific blind spots fail closed if truncated or if they
	// touch any base-diff or PR-scope file.
	relevant := make(map[string]struct{}, len(baseDiffFiles)+len(prScopeFiles))
	for _, f := range baseDiffFiles {
		relevant[normalizeRepoPath(f)] = struct{}{}
	}
	for _, f := range prScopeFiles {
		relevant[normalizeRepoPath(f)] = struct{}{}
	}
	for _, key := range []string{"call_blind", "import_blind", "not_parsed"} {
		total, truncated, paths := coverageGapEntry(coverageGaps[key])
		if total <= 0 {
			continue
		}
		if truncated || len(paths) < total {
			return true
		}
		for _, p := range paths {
			if _, hit := relevant[normalizeRepoPath(p)]; hit {
				return true
			}
		}
	}
	return false
}

func coverageGapEntry(raw any) (total int, truncated bool, paths []string) {
	m, ok := raw.(map[string]any)
	if !ok || m == nil {
		return 0, false, nil
	}
	switch v := m["total"].(type) {
	case float64:
		total = int(v)
	case int:
		total = v
	}
	if b, ok := m["truncated"].(bool); ok {
		truncated = b
	}
	if rawPaths, ok := m["paths"].([]any); ok {
		for _, item := range rawPaths {
			if s, ok := item.(string); ok && s != "" {
				paths = append(paths, s)
			}
		}
	}
	return total, truncated, paths
}

func extractBlastImpactedFiles(blast *devmap.Blast, affectedTests []string) []string {
	var out []string
	if blast != nil {
		for _, seed := range blast.Seeds {
			if p := normalizeRepoPath(seed.FilePath); p != "" {
				out = append(out, p)
			}
		}
		for _, imp := range blast.Impacted {
			if p := normalizeRepoPath(imp.FilePath); p != "" {
				out = append(out, p)
			}
		}
		for _, t := range blast.Tests {
			if p := normalizeRepoPath(t.Path); p != "" {
				out = append(out, p)
			}
		}
	}
	for _, t := range affectedTests {
		if p := normalizeRepoPath(t); p != "" {
			out = append(out, p)
		}
	}
	return dedupAndSortStrings(out)
}

func extractBlastTouchedSymbols(blast *devmap.Blast) []string {
	if blast == nil {
		return nil
	}
	var out []string
	for _, seed := range blast.Seeds {
		if sym := strings.TrimSpace(seed.QualifiedName); sym != "" {
			out = append(out, sym)
		}
	}
	return dedupAndSortStrings(out)
}

func normalizeRepoPath(p string) string {
	p = strings.ReplaceAll(strings.TrimSpace(p), "\\", "/")
	return strings.TrimPrefix(p, "./")
}

// isRebaseInvalidatingBasePath reports whether a file modified on the base
// branch within a checked drift range is a policy, CI, build, bootstrap, or
// dependency manifest file that must always invalidate rebase verdict reuse.
func isRebaseInvalidatingBasePath(p string) bool {
	if verify.IsSensitivePRPath(p) || verify.IsDependencyManifestPath(p) || verify.IsRunnerBootstrapPath(p) {
		return true
	}
	norm := strings.ToLower(normalizeRepoPath(p))
	if norm == "" {
		return false
	}
	for _, dirPrefix := range []string{".github/", ".circleci/", ".buildkite/", ".devcouncil/", ".devmap/"} {
		if strings.HasPrefix(norm, dirPrefix) {
			return true
		}
	}
	base := norm
	if idx := strings.LastIndexByte(norm, '/'); idx >= 0 {
		base = norm[idx+1:]
	}
	switch base {
	case ".devcouncil.yaml", ".devcouncil.yml", ".devcouncil.json", ".devcouncil.toml",
		"devcouncil.yaml", "devcouncil.yml", ".devmap.yaml", ".devmap.yml", ".devmap.toml",
		"codeowners", ".pre-commit-config.yaml", ".pre-commit-config.yml",
		".gitlab-ci.yml", ".travis.yml", "azure-pipelines.yml", "jenkinsfile",
		"go.work", "go.work.sum", "rust-toolchain", "rust-toolchain.toml",
		"makefile", "gnumakefile", "cmakelists.txt",
		"build", "build.bazel", "workspace", "workspace.bazel", "module.bazel",
		"dockerfile", "docker-compose.yml", "docker-compose.yaml", "compose.yml", "compose.yaml",
		"pom.xml", "build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts",
		"gemfile", "gemfile.lock", "composer.json", "composer.lock",
		"setup.py", "pipfile", "poetry.lock", "bun.lock", "bun.lockb",
		"tsconfig.json", "jsconfig.json", "flake.nix", "flake.lock",
		"mix.exs", "mix.lock", "pubspec.yaml", "pubspec.lock",
		"package.swift", "package.resolved",
		"directory.build.props", "directory.build.targets":
		return true
	}
	if strings.HasPrefix(base, "requirements") && strings.HasSuffix(base, ".txt") {
		return true
	}
	for _, suffix := range []string{".csproj", ".fsproj", ".vbproj", ".sln"} {
		if strings.HasSuffix(base, suffix) {
			return true
		}
	}
	return false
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

	devmapBin, err := r.devmapFor(checkout)
	if err != nil {
		return InternalReviewSlice{}, err
	}

	client := devmap.New(devmapBin, checkout.repoDir)
	client.Timeout = timeout
	client.Env = append(append([]string(nil), checkout.baseEnv...), "GOTOOLCHAIN=local")

	needBuild := r.BuildIndex
	if !needBuild {
		if st, err := client.Status(runCtx); err != nil || !st.QueryReady {
			needBuild = true
		}
	}
	if needBuild {
		// Start from the base commit's index, as RunSuite does. Only ahead of a
		// build: the restored index alone would answer for the base, not the head.
		seeded := r.SnapshotCache != nil && r.seedCheckoutFromBaseSnapshot(runCtx, checkout, req, checkout.repoDir)
		report, err := client.Build(runCtx, timeout)
		if err != nil && seeded && runCtx.Err() == nil {
			// DevMap can refuse a restored index, for example while the checkout
			// it was made in still exists. That must not cost the review.
			seeded = false
			if err = os.RemoveAll(filepath.Dir(devmap.StorePath(checkout.repoDir))); err == nil {
				report, err = client.Build(runCtx, timeout)
			}
		}
		if err != nil {
			return InternalReviewSlice{}, fmt.Errorf("build devmap index for review slice: %w", err)
		}
		if seeded {
			r.warnIfSeededColdBuild(req, report)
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

// devmapFor returns the devmap binary to execute for checkout, or "" when none
// is configured. The path is resolved once per checkout.
func (r *CLIRunner) devmapFor(checkout *ephemeralCheckout) (string, error) {
	if checkout.devmapBin == "" {
		bin, err := resolveToolOutside(checkout.repoDir, r.DevMapBin)
		if err != nil {
			return "", err
		}
		checkout.devmapBin = bin
	}
	return checkout.devmapBin, nil
}

// resolveToolOutside is resolveBinaryOutside for an optional tool: an unset path
// stays unset.
func resolveToolOutside(repoDir, candidate string) (string, error) {
	if strings.TrimSpace(candidate) == "" {
		return "", nil
	}
	return resolveBinaryOutside(repoDir, candidate)
}

// resolveBinaryOutside resolves a configured tool binary to the absolute,
// symlink-free path to execute, strictly outside the untrusted checkout.
//
// The tools run with their working directory inside a checkout, and exec
// resolves a relative path that has a separator against that directory, so
// ./bin/devmap would name the pull request's own file. Such paths are refused;
// a bare name is looked up on PATH.
func resolveBinaryOutside(repoDir, candidate string) (string, error) {
	candidate = strings.TrimSpace(candidate)
	if candidate == "" {
		return "", errors.New("binary path is empty")
	}
	path := candidate
	if !filepath.IsAbs(path) {
		if err := refuseRelativeToolPath(path); err != nil {
			return "", err
		}
		found, err := proc.LookPathOutside(path, repoDir)
		if err != nil {
			return "", fmt.Errorf("resolve binary %q outside checkout: %w", candidate, err)
		}
		if path, err = filepath.Abs(found); err != nil {
			return "", fmt.Errorf("resolve binary %q: %w", candidate, err)
		}
	}
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil {
		return "", fmt.Errorf("resolve binary %q: %w", candidate, err)
	}
	if err := ensurePathOutside(repoDir, resolved); err != nil {
		return "", err
	}
	return resolved, nil
}

func refuseRelativeToolPath(path string) error {
	if !filepath.IsAbs(path) && strings.ContainsAny(path, `/\`) {
		return fmt.Errorf("refusing relative binary path %q; configure an absolute path", path)
	}
	return nil
}

// CheckToolPath reports a configured tool path that could not run for any
// checkout: a relative one, or one that names no executable. A server calls it
// at startup, because per checkout the refusal surfaces only as a failing check.
// An unset path is not an error. Each checkout is still checked on its own.
func CheckToolPath(candidate string) error {
	candidate = strings.TrimSpace(candidate)
	if candidate == "" {
		return nil
	}
	if err := refuseRelativeToolPath(candidate); err != nil {
		return err
	}
	_, err := exec.LookPath(candidate)
	return err
}

// ensurePathOutside refuses a candidate that is inside root, or whose position
// relative to root cannot be determined.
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
		return fmt.Errorf("refusing binary %q: cannot place it relative to the untrusted repository checkout: %w", candidate, err)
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
