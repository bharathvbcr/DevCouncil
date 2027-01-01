package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/pipeline"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

type prGateEvalOptions struct {
	Root                     string
	BaseSHA                  string
	HeadSHA                  string
	Mode                     string
	DevmapFlag               string
	DCVerifyFlag             string
	DCRedactFlag             string
	PrecomputedVerifyJSON    string
	AllowLocalRedactFallback bool
	Format                   string
	JSONOut                  string
	MarkdownOut              string
	SARIFOut                 string
	EmitAnnotations          bool
	BuildIndex               bool
	CoveragePath             string
	Timeout                  time.Duration

	// AccessProvenance runs the advisory DevMap access-provenance adapter for
	// blast seeds.
	AccessProvenance bool

	StrictUnattributed   bool
	FullSuiteVerifiedSHA string

	// EnforceCoverage and MinCoverageRatio come from trusted CLI flags (never
	// the PR tree) and turn on strict diff-coverage enforcement.
	EnforceCoverage  bool
	MinCoverageRatio float64

	// CheckCollisions compares blast seeds against branch symbol claims in
	// refs/notes/waylode-claims on local remote-tracking heads.
	CheckCollisions bool

	// MergeTree enables opt-in 1-by-N target-vs-sibling `git merge-tree` checks.
	MergeTree bool
	// MergeQueue enables opt-in `devmap merge-queue-plan` across head and siblings.
	MergeQueue bool
	// Siblings lists optional sibling refs/SHAs for MergeTree and MergeQueue.
	Siblings []string

	// OnStage, when non-nil, is told which stage is about to run. Display only.
	OnStage func(prgate.ProgressStage)
}

func evaluateAndEmitPRGate(ctx context.Context, opts prGateEvalOptions) (prgate.Report, int) {
	if opts.Mode == "off" {
		res := pipeline.Run(ctx, pipeline.Options{
			Mode:    "off",
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
		})
		if err := emitPRGateOutputs(ctx, res.Report, nil, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return res.Report, prgate.ExitError
		}
		return res.Report, res.Report.ExitCode
	}

	// Resolve dcredact egress scrubber outside repository using shared strict
	// policy. Missing, repo-local, or failing binaries fail closed with
	// ExitError unless an explicit local-only override is configured.
	scrubber, dcredactErr := resolvePRGateDCRedact(opts.Root, opts.DCRedactFlag, opts.AllowLocalRedactFallback)
	if dcredactErr != nil {
		console.Errorf("pr-gate: %v\n", dcredactErr)
		return prgate.Report{Outcome: prgate.OutcomeError, ExitCode: prgate.ExitError}, prgate.ExitError
	}

	var (
		gitSession       *proc.GitSession
		precomputedRange *verify.RangeResult
	)
	if strings.TrimSpace(opts.PrecomputedVerifyJSON) != "" {
		if opts.EnforceCoverage || strings.TrimSpace(opts.CoveragePath) != "" {
			console.Errorf("pr-gate: --precomputed-verify-json cannot be combined with --coverage or --enforce-coverage\n")
			return prgate.Report{Outcome: prgate.OutcomeError, ExitCode: prgate.ExitError}, prgate.ExitError
		}
		if g, gitSessErr := proc.NewGitSession(opts.Root); gitSessErr == nil {
			gitSession = g
			if actualHead, headErr := gitrev.ResolveRevSession(ctx, g, "HEAD"); headErr == nil {
				headSHA := opts.HeadSHA
				if headSHA == "" {
					headSHA = actualHead
				}
				if actualHead == headSHA {
					mergeBaseSHA, mbErr := gitrev.MergeBaseSession(ctx, g, opts.BaseSHA, headSHA)
					if mbErr != nil {
						console.Errorf("pr-gate: cannot validate --precomputed-verify-json: merge-base(%s, %s): %v\n", opts.BaseSHA, headSHA, mbErr)
						return prgate.Report{Outcome: prgate.OutcomeError, ExitCode: prgate.ExitError}, prgate.ExitError
					}
					precomputed, loadErr := loadPrecomputedVerifyHandoff(
						opts.Root,
						opts.PrecomputedVerifyJSON,
						opts.BaseSHA,
						mergeBaseSHA,
						headSHA,
						opts.Mode,
					)
					if loadErr != nil {
						console.Errorf("pr-gate: %v\n", loadErr)
						return prgate.Report{Outcome: prgate.OutcomeError, ExitCode: prgate.ExitError}, prgate.ExitError
					}
					precomputedRange = &precomputed
				}
			}
		}
	}

	var extraEval func(ctx context.Context, git *proc.GitSession, mergeBaseSHA, headSHA string, rangeGitErr error, in *prgate.EvalInput)
	var siblingNotice *prgate.NoticeItem
	if siblingChecks := opts.MergeTree || opts.MergeQueue; siblingChecks && len(opts.Siblings) == 0 {
		siblingNotice = noSiblingNotice()
	} else if siblingChecks {
		extraEval = func(runCtx context.Context, git *proc.GitSession, _, headSHA string, rangeGitErr error, in *prgate.EvalInput) {
			if rangeGitErr != nil {
				return
			}
			siblingNotice = attachStandaloneSiblingChecks(runCtx, opts, git, headSHA, in)
		}
	}

	res := pipeline.Run(ctx, pipeline.Options{
		Root:                     opts.Root,
		BaseSHA:                  opts.BaseSHA,
		HeadSHA:                  opts.HeadSHA,
		Mode:                     opts.Mode,
		DevMapBin:                opts.DevmapFlag,
		DCVerifyBin:              opts.DCVerifyFlag,
		DCRedactBin:              opts.DCRedactFlag,
		AllowLocalRedactFallback: opts.AllowLocalRedactFallback,
		BuildIndex:               opts.BuildIndex,
		Timeout:                  opts.Timeout,
		Git:                      gitSession,
		CoveragePath:             opts.CoveragePath,
		EnforceCoverage:          opts.EnforceCoverage,
		MinCoverageRatio:         opts.MinCoverageRatio,
		AccessProvenance:         opts.AccessProvenance,
		StrictUnattributed:       opts.StrictUnattributed,
		FullSuiteVerifiedSHA:     opts.FullSuiteVerifiedSHA,
		CheckCollisions:          opts.CheckCollisions,
		PrecomputedRange:         precomputedRange,
		ExtraEval:                extraEval,
		OnStage:                  opts.OnStage,
	})
	if siblingNotice != nil {
		res.Report.Notices = append(res.Report.Notices, *siblingNotice)
		res.Report.Summary.Notices = len(res.Report.Notices)
	}

	if err := emitPRGateOutputs(ctx, res.Report, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return res.Report, prgate.ExitError
	}
	return res.Report, res.Report.ExitCode
}

func runPRGateAction(args []string) int {
	// Never allow repo-controlled or ambient env vars to override pinned binaries
	// or weaken fail-closed behavior.
	for _, key := range []string{
		"MANVI_VERIFY_BINARY",
		"MANVI_MAP_BINARY",
		"MANVI_REDACT_BINARY",
		"DEVMAP_BIN",
		"DCREDACT_BIN",
		"DEVCOUNCIL_ALLOW_NO_DCVERIFY",
	} {
		_ = os.Unsetenv(key)
	}

	fs := flag.NewFlagSet("pr-gate action", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)

	var (
		modeFlag               string
		reviewModeFlag         string
		manviFlag              string
		manviAllowEgressFlag   string
		postReviewFlag         string
		repoFlag               string
		workspaceFlag          string
		binDirFlag             string
		dcredactFlag           string
		coverageFlag           string
		enforceCoverageFlag    string
		minCoverageRatioFlag   string
		strictUnattributedFlag string
		fullSuiteVerifiedFlag  string
		baseFlag               string
		headFlag               string
		buildIndexFlag         string
		timeout                time.Duration
		outDirFlag             string
		postCommentFlag        string
		postStatusFlag         string
		uploadSARIFFlag        string
		relayURL               string
		relayAudience          string
		repoVisibility         string
		repoPrivate            string
		githubRepository       string
		githubRepoIDFlag       string
		prHeadRepoIDFlag       string
		prNumberFlag           string
		githubAPIBase          string
		deferExitCode          bool
		mergeTreeFlag          string
		mergeQueueFlag         string
		siblingsFlag           string
		siblingFlags           stringSliceFlag
	)

	fs.StringVar(&modeFlag, "mode", "enforce", "gate mode: enforce, advisory, or off")
	fs.StringVar(&reviewModeFlag, "review-mode", "gate-only", "review mode: gate-only or manvi-review (never read from PR tree)")
	fs.StringVar(&manviFlag, "manvi", "", "optional manvi binary path outside workspace/repo (defaults to <bin-dir>/manvi in manvi-review mode)")
	fs.StringVar(&manviAllowEgressFlag, "manvi-allow-egress", "", "optional explicit egress consent value passed to manvi review --allow-egress (never read from PR tree)")
	fs.StringVar(&postReviewFlag, "post-review", "true", "post scrubbed Manvi inline PR review on same-repo PRs in manvi-review mode (true|false)")
	fs.StringVar(&repoFlag, "repo", os.Getenv("GITHUB_WORKSPACE"), "repository directory to analyze")
	fs.StringVar(&workspaceFlag, "workspace", os.Getenv("GITHUB_WORKSPACE"), "GITHUB_WORKSPACE directory for untrusted-path checks")
	fs.StringVar(&binDirFlag, "bin-dir", "", "directory outside workspace/repo containing devmap, dcverify, and optional dcredact")
	fs.StringVar(&dcredactFlag, "dcredact", "", "dcredact binary path outside workspace/repo (required when not bundled in --bin-dir)")
	fs.StringVar(&coverageFlag, "coverage", "", "optional coverage profile path")
	fs.StringVar(&enforceCoverageFlag, "enforce-coverage", "auto", "diff coverage enforcement mode: auto, true, or false (never read from PR tree)")
	fs.StringVar(&minCoverageRatioFlag, "min-coverage-ratio", "0.0", "minimum added-line coverage ratio in [0.0, 1.0] when diff coverage enforcement is enabled")
	fs.StringVar(&strictUnattributedFlag, "strict-unattributed", "false", "promote outside_every_symbol blast notices to degraded checks (true|false; never read from PR tree)")
	fs.StringVar(&fullSuiteVerifiedFlag, "full-suite-verified", "", "trusted CI 40-hex commit SHA verified by full test suite fallback (must match head SHA; never read from PR tree)")
	fs.StringVar(&baseFlag, "base", "", "PR base commit SHA (40-hex)")
	fs.StringVar(&headFlag, "head", "", "PR head commit SHA (40-hex)")
	fs.StringVar(&buildIndexFlag, "build-index", "true", "whether to run devmap build before blast (true|false)")
	fs.DurationVar(&timeout, "timeout", 5*time.Minute, "timeout for devmap build and blast")
	fs.StringVar(&outDirFlag, "out-dir", "", "output directory for report files (defaults to $RUNNER_TEMP/devcouncil-pr-gate-out)")
	fs.StringVar(&postCommentFlag, "post-comment", "true", "post or update sticky PR comment on same-repo PRs (true|false)")
	fs.StringVar(&postStatusFlag, "post-status", "true", "post commit status on same-repo PRs (true|false)")
	fs.StringVar(&uploadSARIFFlag, "upload-sarif", "false", "validate upload-sarif boolean input (true|false)")
	fs.StringVar(&relayURL, "relay-url", "", "optional GitPulse Relay https:// base URL for private-repo OIDC auth")
	fs.StringVar(&relayAudience, "relay-audience", "", "optional OIDC audience for relay-url")
	fs.StringVar(&repoVisibility, "repo-visibility", "", "GitHub repository visibility (public|private|internal)")
	fs.StringVar(&repoPrivate, "repo-private", "", "GitHub repository private flag (true|false)")
	fs.StringVar(&githubRepository, "github-repository", os.Getenv("GITHUB_REPOSITORY"), "owner/repo")
	fs.StringVar(&githubRepoIDFlag, "github-repo-id", "", "numeric GitHub repository ID")
	fs.StringVar(&prHeadRepoIDFlag, "pr-head-repo-id", "", "numeric pull_request.head.repo.id")
	fs.StringVar(&prNumberFlag, "pr-number", "", "numeric pull_request.number")
	fs.StringVar(&githubAPIBase, "github-api-base", os.Getenv("GITHUB_API_URL"), "GitHub REST API base URL")
	fs.BoolVar(&deferExitCode, "defer-exit-code", false, "exit 0 after writing exit_code to GITHUB_OUTPUT so subsequent action steps run")
	fs.StringVar(&mergeTreeFlag, "merge-tree", "false", "run hardened 3-way git merge-tree checks against sibling refs (true|false)")
	fs.StringVar(&mergeQueueFlag, "merge-queue", "false", "run devmap merge-queue-plan across head and sibling refs against the base commit (true|false)")
	fs.StringVar(&siblingsFlag, "siblings", "", "optional comma- or newline-separated sibling commit SHAs or git refs")
	fs.Var(&siblingFlags, "sibling", "sibling commit SHA or git ref for merge-tree and merge-queue (repeatable)")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: unexpected positional argument(s): %s", strings.Join(fs.Args(), " ")))
		return prgate.ExitUsage
	}

	mode, err := verify.NormalizeRangeMode(modeFlag)
	if err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: invalid mode '%s' (expected enforce, advisory, or off)", modeFlag))
		return prgate.ExitUsage
	}
	reviewMode := strings.TrimSpace(reviewModeFlag)
	if reviewMode != "gate-only" && reviewMode != "manvi-review" {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: invalid review-mode '%s' (expected gate-only or manvi-review)", reviewModeFlag))
		return prgate.ExitUsage
	}
	postReview, err := parseStrictBool(postReviewFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: post-review must be true or false")
		return prgate.ExitUsage
	}
	reviewTimeout := defaultPRGateReviewTimeout
	if reviewMode == "manvi-review" {
		if reviewTimeout, err = prGateReviewTimeout(); err != nil {
			emitWorkflowError("devcouncil pr-gate: " + err.Error())
			return prgate.ExitUsage
		}
	}

	if mode != "off" {
		if !gitrev.IsSHA40(baseFlag) {
			emitWorkflowError("devcouncil pr-gate: base-sha must be a 40-char lowercase hex SHA")
			return prgate.ExitUsage
		}
		if !gitrev.IsSHA40(headFlag) {
			emitWorkflowError("devcouncil pr-gate: head-sha must be a 40-char lowercase hex SHA")
			return prgate.ExitUsage
		}
		if fullSuiteVerifiedFlag != "" && !gitrev.IsSHA40(fullSuiteVerifiedFlag) {
			emitWorkflowError("devcouncil pr-gate: full-suite-verified must be a 40-char lowercase hex SHA")
			return prgate.ExitUsage
		}
	}

	enforceCoverage, err := parseEnforceCoverage(enforceCoverageFlag, mode, coverageFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: enforce-coverage must be auto, true, or false")
		return prgate.ExitUsage
	}
	minCoverageRatio, err := parseMinCoverageRatio(minCoverageRatioFlag)
	if err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: min-coverage-ratio must be a finite number in [0.0, 1.0] (got %q)", minCoverageRatioFlag))
		return prgate.ExitUsage
	}
	strictUnattributed, err := parseStrictBool(strictUnattributedFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: strict-unattributed must be true or false")
		return prgate.ExitUsage
	}

	buildIndex, err := parseStrictBool(buildIndexFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: build-index must be true or false")
		return prgate.ExitUsage
	}
	if _, err := parseStrictBool(uploadSARIFFlag); err != nil {
		emitWorkflowError("devcouncil pr-gate: upload-sarif must be true or false")
		return prgate.ExitUsage
	}
	postComment, err := parseStrictBool(postCommentFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: post-comment must be true or false")
		return prgate.ExitUsage
	}
	postStatus, err := parseStrictBool(postStatusFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: post-status must be true or false")
		return prgate.ExitUsage
	}
	mergeTree, err := parseStrictBool(mergeTreeFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: merge-tree must be true or false")
		return prgate.ExitUsage
	}
	mergeQueue, err := parseStrictBool(mergeQueueFlag)
	if err != nil {
		emitWorkflowError("devcouncil pr-gate: merge-queue must be true or false")
		return prgate.ExitUsage
	}
	siblings := parseSiblingRefs(siblingsFlag, siblingFlags)
	if mode != "off" {
		for _, sib := range siblings {
			if !gitrev.IsRefToken(sib) {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: invalid sibling ref %q", sib))
				return prgate.ExitUsage
			}
		}
	}

	cleanRepo, err := checkProjectRoot(repoFlag, "--repo")
	if err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: %v", err))
		return prgate.ExitUsage
	}
	repoReal, err := resolveRealPath(cleanRepo)
	if err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: resolve repo directory: %v", err))
		return prgate.ExitUsage
	}

	untrustedRoots := []string{repoReal}
	if strings.TrimSpace(workspaceFlag) != "" {
		if wsReal, wsErr := resolveRealPath(workspaceFlag); wsErr == nil {
			untrustedRoots = append(untrustedRoots, wsReal)
		}
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	// 1. Optional private-repository OIDC authorization via GitPulse Relay.
	if mode != "off" && strings.TrimSpace(relayURL) != "" {
		res, authErr := prgate.AuthorizeOIDC(ctx, prgate.OIDCAuthConfig{
			RelayURL:       relayURL,
			Audience:       relayAudience,
			RepoVisibility: repoVisibility,
			RepoPrivate:    repoPrivate,
			RequestURL:     os.Getenv("ACTIONS_ID_TOKEN_REQUEST_URL"),
			RequestToken:   os.Getenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
		})
		if authErr != nil {
			emitWorkflowError("devcouncil pr-gate: " + authErr.Error())
			return prgate.ExitError
		}
		if res.Bypassed {
			fmt.Fprintln(os.Stdout, gitrev.Annotate("notice", "DevCouncil PR Gate: public repository detected; bypassing relay authorization (free tier)."))
		}
	}

	// 2. Validate binary directory, required tools, optional dcredact, optional manvi, and coverage path.
	var devmapBin, dcverifyBin, dcredactBin, manviBin, coverageReal string
	var dcredactScrubber *redact.Scrubber
	if mode != "off" {
		if strings.TrimSpace(binDirFlag) == "" {
			emitWorkflowError("devcouncil pr-gate: binary-dir does not exist")
			return prgate.ExitError
		}
		binDirInfo, statErr := os.Stat(binDirFlag)
		if statErr != nil || !binDirInfo.IsDir() {
			emitWorkflowError("devcouncil pr-gate: binary-dir does not exist")
			return prgate.ExitError
		}
		binDirReal, err := ensureOutsideDirs(binDirFlag, untrustedRoots)
		if err != nil {
			emitWorkflowError("devcouncil pr-gate: " + err.Error())
			return prgate.ExitError
		}

		for _, tool := range []struct {
			name string
			dst  *string
		}{
			{"devmap", &devmapBin},
			{"dcverify", &dcverifyBin},
		} {
			candidate := filepath.Join(binDirReal, tool.name)
			if !isExecutableFile(candidate) {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: required executable %s not found in binary directory", tool.name))
				return prgate.ExitError
			}
			resolved, err := ensureOutsideDirs(candidate, untrustedRoots)
			if err != nil {
				emitWorkflowError("devcouncil pr-gate: " + err.Error())
				return prgate.ExitError
			}
			*tool.dst = resolved
		}

		dcredactCandidate := strings.TrimSpace(dcredactFlag)
		if dcredactCandidate == "" {
			dcredactCandidate = filepath.Join(binDirReal, "dcredact")
		}
		var dcredactErr error
		dcredactScrubber, dcredactErr = redact.ResolveStrict(redact.StrictOptions{
			Root:                repoReal,
			ExplicitPath:        dcredactCandidate,
			ExtraUntrustedRoots: untrustedRoots,
		})
		if dcredactErr != nil {
			emitWorkflowError("devcouncil pr-gate: required dcredact binary could not be resolved: " + dcredactErr.Error())
			return prgate.ExitError
		}
		dcredactBin = dcredactScrubber.Client.Binary

		if reviewMode == "manvi-review" {
			manviCandidate := strings.TrimSpace(manviFlag)
			if manviCandidate == "" {
				manviCandidate = filepath.Join(binDirReal, "manvi")
			}
			if !isExecutableFile(manviCandidate) {
				emitWorkflowError("devcouncil pr-gate: required executable manvi not found outside workspace/repo")
				return prgate.ExitError
			}
			resolved, err := ensureOutsideDirs(manviCandidate, untrustedRoots)
			if err != nil {
				emitWorkflowError("devcouncil pr-gate: " + err.Error())
				return prgate.ExitError
			}
			manviBin = resolved
		}

		if strings.TrimSpace(coverageFlag) != "" {
			covInfo, covErr := os.Stat(coverageFlag)
			if covErr != nil || covInfo.IsDir() {
				emitWorkflowError("devcouncil pr-gate: coverage profile does not exist")
				return prgate.ExitError
			}
			covResolved, covErr := resolveRealPath(coverageFlag)
			if covErr != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: resolve coverage profile: %v", covErr))
				return prgate.ExitError
			}
			coverageReal = covResolved
		}
	}

	// 3. Prepare output directory and run PR gate evaluation.
	outDir := strings.TrimSpace(outDirFlag)
	if outDir == "" {
		runnerTemp := strings.TrimSpace(os.Getenv("RUNNER_TEMP"))
		if runnerTemp == "" {
			runnerTemp = os.TempDir()
		}
		outDir = filepath.Join(runnerTemp, "devcouncil-pr-gate-out")
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: create output dir: %v", err))
		return prgate.ExitError
	}

	jsonOut := filepath.Join(outDir, "pr-gate.json")
	mdOut := filepath.Join(outDir, "pr-gate.md")
	sarifOut := filepath.Join(outDir, "pr-gate.sarif")

	// Live progress in the sticky comment. The deferred finish covers every return
	// below, so the comment cannot go on saying that a review is running.
	var progress *prGateProgress
	if mode != "off" && postComment {
		progress = startPRGateProgress(ctx, prGateProgressOptions{
			Style:            prGateProgressStyle(),
			AgentReview:      reviewMode == "manvi-review",
			APIBase:          githubAPIBase,
			GitHubRepository: githubRepository,
			BaseRepoID:       githubRepoIDFlag,
			HeadRepoID:       prHeadRepoIDFlag,
			PRNumber:         prNumberFlag,
			HeadSHA:          headFlag,
		})
		defer progress.finish()
	}

	rep, exitCode := evaluateAndEmitPRGate(ctx, prGateEvalOptions{
		Root:         repoReal,
		BaseSHA:      baseFlag,
		HeadSHA:      headFlag,
		Mode:         mode,
		DevmapFlag:   devmapBin,
		DCVerifyFlag: dcverifyBin,
		DCRedactFlag: dcredactBin,
		Format:       "annotations",
		JSONOut:      jsonOut,
		MarkdownOut:  mdOut,
		SARIFOut:     sarifOut,
		BuildIndex:   buildIndex,
		CoveragePath: coverageReal,
		Timeout:      timeout,
		// Same default as `pr-gate --access-provenance`: the advisory
		// adapter never changes the exit code.
		AccessProvenance:     true,
		StrictUnattributed:   strictUnattributed,
		FullSuiteVerifiedSHA: fullSuiteVerifiedFlag,
		// Same default as `pr-gate --check-collisions`.
		CheckCollisions:  true,
		MergeTree:        mergeTree,
		MergeQueue:       mergeQueue,
		Siblings:         siblings,
		EnforceCoverage:  enforceCoverage,
		MinCoverageRatio: minCoverageRatio,
		OnStage:          progress.stage,
	})
	progress.staticReport(mdOut)

	outcome := rep.Outcome
	if outcome == "" {
		outcome = prgate.OutcomeError
	}
	hasSARIF := false
	if info, err := os.Stat(sarifOut); err == nil && !info.IsDir() {
		hasSARIF = true
	}

	// 3b. In manvi-review mode, run `manvi review --json --refresh-devmap-index`
	// directly (no separate harness) and write bounded `pr-review.json` into outDir.
	var (
		reviewOutPath  string
		reviewReq      *prgate.PullRequestReviewRequest
		reconcileScope prgate.ThreadReconciliationScope
	)
	if mode != "off" && reviewMode == "manvi-review" {
		reviewOut := filepath.Join(outDir, "pr-review.json")
		// Shows the finished static report while the review runs.
		progress.stage(prgate.StageAgent)
		agentSection := agentReviewFailedSection
		rewriteMarkdown := func() bool {
			if err := rewritePRGateMarkdown(ctx, mdOut, rep, agentSection, dcredactScrubber); err != nil {
				emitWorkflowError("devcouncil pr-gate: " + err.Error())
				return false
			}
			return true
		}
		// recordReview makes the report agree with the review: the commit status,
		// pr-gate.json, pr-gate.md and the action's outputs must not say more than
		// it does.
		recordReview := func(newOutcome string, newExitCode int, state, description string) bool {
			outcome, exitCode = newOutcome, newExitCode
			rep.Outcome, rep.ExitCode = newOutcome, newExitCode
			rep.StatusState, rep.StatusDescription = state, description
			rawJSON, err := prgate.RenderJSON(rep)
			if err != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: render pr-gate.json: %v", err))
				return false
			}
			scrubbedJSON, err := prgate.ScrubJSON(ctx, rawJSON, dcredactScrubber)
			if err != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: scrub pr-gate.json: %v", err))
				return false
			}
			if err := writeFileAtomic(jsonOut, scrubbedJSON); err != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write pr-gate.json: %v", err))
				return false
			}
			return rewriteMarkdown()
		}
		prNumber, _ := parsePositiveInt(prNumberFlag)
		prTitle, prDescription := pullRequestTextFromEvent(os.Getenv("GITHUB_EVENT_PATH"), prNumber)
		parsedReq, reviewBytes, parsedScope, manviExitCode, revErr := runManviReviewAction(ctx, manviReviewActionOptions{
			ManviBin:    manviBin,
			DevmapBin:   devmapBin,
			DCVerifyBin: dcverifyBin,
			DCRedactBin: dcredactBin,
			Scrubber:    dcredactScrubber,
			RepoRoot:    repoReal,
			BaseSHA:     baseFlag,
			HeadSHA:     headFlag,
			AllowEgress: manviAllowEgressFlag,
			Timeout:     reviewTimeout,
			Repository:  githubRepository,
			PRNumber:    prNumber,
			Title:       prTitle,
			Description: prDescription,
			Progress:    progress,
		})
		if revErr != nil {
			emitWorkflowError("devcouncil pr-gate: manvi review: " + revErr.Error())
			if !recordReview(prgate.OutcomeError, prgate.ExitError, "error", "devcouncil pr-gate: manvi review failed") {
				return prgate.ExitError
			}
		} else if err := writeFileAtomic(reviewOut, reviewBytes); err != nil {
			emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write pr-review.json: %v", err))
			if !recordReview(prgate.OutcomeError, prgate.ExitError, "error", "devcouncil pr-gate: failed to write pr-review.json") {
				return prgate.ExitError
			}
		} else {
			reviewOutPath = reviewOut
			reviewReq = parsedReq
			reconcileScope = parsedScope
			agentSection = prgate.AgentReviewSection(manviReviewSummary(reviewBytes, manviExitCode))
			finding := ""
			switch manviExitCode {
			case manviReviewExitChangesRequired:
				finding = "devcouncil pr-gate: manvi review requires changes"
			case manviReviewExitNeedsReview:
				finding = "devcouncil pr-gate: manvi review has a coverage gap; manual review required"
				fmt.Fprintln(os.Stdout, gitrev.Annotate("warning", "DevCouncil PR Gate: manvi review reported needs_review (exit 11): coverage gap detected; manual review required."))
				if strings.TrimSpace(reviewReq.Body) == "" && len(reviewReq.Comments) == 0 {
					reviewReq.Body = "Manvi review reported `needs_review` (coverage gap); manual review is required."
				}
			}
			// A gate that already failed keeps its own, earlier reason.
			if finding != "" && exitCode == prgate.ExitPass {
				recorded := false
				if mode == "enforce" {
					recorded = recordReview(prgate.OutcomeFailure, prgate.ExitFail, "failure", finding)
				} else {
					recorded = recordReview(outcome, exitCode, rep.StatusState, finding+" (advisory)")
				}
				if !recorded {
					return prgate.ExitError
				}
			} else if !rewriteMarkdown() {
				return prgate.ExitError
			}
		}
	}

	// 4. Write GitHub Job Summary for all PRs (including forks) unless skipped.
	var mdText string
	if mdBytes, err := os.ReadFile(mdOut); err == nil {
		mdText = string(mdBytes)
		if outcome != prgate.OutcomeSkipped {
			if err := appendGitHubSummary(os.Getenv("GITHUB_STEP_SUMMARY"), mdBytes); err != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write GITHUB_STEP_SUMMARY: %v", err))
				return prgate.ExitError
			}
		}
	}

	// 5. Write GITHUB_OUTPUT.
	if err := writeGitHubOutput(os.Getenv("GITHUB_OUTPUT"), [][2]string{
		{"outcome", outcome},
		{"exit_code", strconv.Itoa(exitCode)},
		{"should_post", strconv.FormatBool(rep.ShouldPost)},
		{"status_state", rep.StatusState},
		{"has_sarif", strconv.FormatBool(hasSARIF)},
		{"report_json", jsonOut},
		{"report_markdown", mdOut},
		{"report_sarif", sarifOut},
		{"review_json", reviewOutPath},
	}); err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write GITHUB_OUTPUT: %v", err))
		return prgate.ExitError
	}

	// 6. Post commit status, sticky PR comment, and optional Manvi inline PR review for same-repo PRs only.
	wantPostReview := reviewMode == "manvi-review" && postReview && reviewReq != nil
	if (rep.ShouldPost && (postComment || postStatus)) || wantPostReview {
		ghRepoID, _ := parsePositiveInt64(githubRepoIDFlag)
		prHeadRepoID, _ := parsePositiveInt64(prHeadRepoIDFlag)
		if prHeadRepoID <= 0 || ghRepoID <= 0 || prHeadRepoID != ghRepoID {
			fmt.Fprintln(os.Stdout, gitrev.Annotate("notice", "DevCouncil PR Gate: fork pull request detected; skipping PR comment, inline review, and commit status writes (Job Summary written)."))
		} else {
			if !gitrev.IsSHA40(headFlag) {
				emitWorkflowError("DevCouncil PR Gate: refusing to post status without a valid 40-hex pull_request.head.sha")
				return prgate.ExitError
			}
			owner, repoName, err := prgate.SplitRepository(githubRepository)
			if err != nil {
				emitWorkflowError("DevCouncil PR Gate: " + err.Error())
				return prgate.ExitError
			}
			scrubber := dcredactScrubber
			if scrubber == nil && dcredactBin != "" {
				scrubber, err = resolvePRGateDCRedact(repoReal, dcredactBin, false)
				if err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			client := &prgate.GitHubClient{
				APIBase:  githubAPIBase,
				Token:    githubTokenFromEnv(),
				Scrubber: scrubber,
			}
			_, runURL := prGateActionsRun(githubRepository)
			failClosed := func(desc string) int {
				emitWorkflowError(desc)
				if rep.ShouldPost && postStatus {
					if statusErr := client.CreateCommitStatusWithTarget(ctx, owner, repoName, headFlag, "error", desc, runURL); statusErr != nil {
						emitWorkflowError("DevCouncil PR Gate: " + statusErr.Error())
					}
				}
				return prgate.ExitError
			}
			prNumber, _ := parsePositiveInt(prNumberFlag)
			var (
				hasScrubbedReview bool
				scrubbedReviewReq prgate.PullRequestReviewRequest
			)
			if wantPostReview && prNumber > 0 {
				if reviewReq.CommitID != headFlag {
					return failClosed("devcouncil pr-gate: review artifact head_sha does not match head SHA")
				}
				scrubbedReviewReq, hasScrubbedReview, err = prgate.PreparePullRequestReview(ctx, client, owner, repoName, prNumber, *reviewReq, scrubber)
				if err != nil {
					return failClosed("devcouncil pr-gate: review egress scrubbing failed")
				}
			}
			if rep.ShouldPost && postComment && prNumber > 0 && mdText != "" {
				if err := upsertPRGateResult(ctx, progress, client, owner, repoName, prNumber, headFlag, mdText); err != nil {
					return failClosed("devcouncil pr-gate: upsert sticky comment failed")
				}
			}
			if hasScrubbedReview {
				if _, err := client.CreatePullRequestReview(ctx, owner, repoName, prNumber, scrubbedReviewReq); err != nil {
					return failClosed("devcouncil pr-gate: post pull request review failed")
				}
			}
			if wantPostReview && prNumber > 0 {
				activeReviewComments := slices.Concat(reviewReq.Comments, reviewReq.Unplaced)
				resolved, err := prgate.ResolveAddressedThreads(ctx, client, client, owner, repoName, prNumber, activeReviewComments, reconcileScope)
				if err != nil {
					fmt.Fprintln(os.Stdout, gitrev.Annotate("warning", fmt.Sprintf("devcouncil pr-gate: some addressed review threads stay open (%d resolved): %v", resolved, err)))
				}
			}
			if rep.ShouldPost && postStatus {
				if err := client.CreateCommitStatusWithTarget(ctx, owner, repoName, headFlag, rep.StatusState, rep.StatusDescription, runURL); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			progress.settle()
		}
	}

	if deferExitCode {
		return 0
	}
	return exitCode
}

func runPRGateResolvePR(args []string) int {
	fs := flag.NewFlagSet("pr-gate resolve-pr", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)

	var (
		githubRepository string
		baseRepoIDFlag   string
		headSHA          string
		headRepoIDFlag   string
		wrPRsJSON        string
		metaOut          string
		githubOutputPath string
		githubAPIBase    string
	)
	fs.StringVar(&githubRepository, "github-repository", os.Getenv("GITHUB_REPOSITORY"), "owner/repo")
	fs.StringVar(&baseRepoIDFlag, "base-repo-id", os.Getenv("GITHUB_REPO_ID"), "numeric base repository ID")
	fs.StringVar(&headSHA, "head-sha", os.Getenv("WR_HEAD_SHA"), "40-hex workflow_run.head_sha")
	fs.StringVar(&headRepoIDFlag, "head-repo-id", os.Getenv("WR_HEAD_REPO_ID"), "numeric workflow_run.head_repository.id")
	fs.StringVar(&wrPRsJSON, "workflow-run-prs-json", os.Getenv("WR_PULL_REQUESTS_JSON"), "JSON array from workflow_run.pull_requests")
	fs.StringVar(&metaOut, "meta-out", "", "optional path to write devcouncil.pr_gate_meta/v1 JSON")
	fs.StringVar(&githubOutputPath, "github-output", os.Getenv("GITHUB_OUTPUT"), "path to GITHUB_OUTPUT file")
	fs.StringVar(&githubAPIBase, "github-api-base", os.Getenv("GITHUB_API_URL"), "GitHub REST API base URL")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: unexpected positional argument(s): %s", strings.Join(fs.Args(), " ")))
		return prgate.ExitUsage
	}

	owner, repoName, err := prgate.SplitRepository(githubRepository)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: " + err.Error())
		return prgate.ExitError
	}
	headRepoID, err := parsePositiveInt64(headRepoIDFlag)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: invalid workflow_run.head_repository.id")
		return prgate.ExitError
	}
	baseRepoID, err := parsePositiveInt64(baseRepoIDFlag)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: invalid base repository id")
		return prgate.ExitError
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	client := &prgate.GitHubClient{
		APIBase: githubAPIBase,
		Token:   githubTokenFromEnv(),
	}
	pr, err := client.ResolvePullRequest(ctx, prgate.ResolvePRRequest{
		Owner:              owner,
		Repo:               repoName,
		HeadSHA:            headSHA,
		HeadRepoID:         headRepoID,
		BaseRepoID:         baseRepoID,
		WorkflowRunPRsJSON: wrPRsJSON,
	})
	if errors.Is(err, prgate.ErrPullRequestSuperseded) {
		// On this output the workflow skips the analysis, and `pr-gate post`
		// writes an `error` status instead of a result.
		if err := writeGitHubOutput(githubOutputPath, [][2]string{{"superseded", "true"}}); err != nil {
			emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: write GITHUB_OUTPUT: %v", err))
			return prgate.ExitError
		}
		emitWorkflowNotice("DevCouncil PR Gate: nothing to review; not a pass: " + err.Error())
		return 0
	}
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: " + err.Error())
		return prgate.ExitError
	}

	meta := prgate.PRMeta{
		Schema:     prgate.MetaSchemaVersion,
		PRNumber:   pr.Number,
		HeadSHA:    pr.HeadSHA,
		BaseSHA:    pr.BaseSHA,
		HeadRepoID: pr.HeadRepoID,
		BaseRepoID: pr.BaseRepoID,
	}
	metaBytes, err := prgate.MarshalMeta(meta)
	if err != nil {
		emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: marshal metadata: %v", err))
		return prgate.ExitError
	}
	if strings.TrimSpace(metaOut) != "" {
		if err := writeFileAtomic(metaOut, metaBytes); err != nil {
			emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: write metadata: %v", err))
			return prgate.ExitError
		}
	}
	if err := writeGitHubOutput(githubOutputPath, [][2]string{
		{"pr_number", strconv.Itoa(pr.Number)},
		{"head_sha", pr.HeadSHA},
		{"base_sha", pr.BaseSHA},
		{"head_repo_id", strconv.FormatInt(pr.HeadRepoID, 10)},
		{"base_repo_id", strconv.FormatInt(pr.BaseRepoID, 10)},
	}); err != nil {
		emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: write GITHUB_OUTPUT: %v", err))
		return prgate.ExitError
	}
	_, _ = os.Stdout.Write(metaBytes)
	return 0
}

func runPRGatePost(args []string) int {
	fs := flag.NewFlagSet("pr-gate post", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)

	var (
		artifactsDir         string
		dcredactFlag         string
		githubRepository     string
		baseRepoIDFlag       string
		workflowRunHeadSHA   string
		workflowRunHeadIDStr string
		analysisResult       string
		superseded           bool
		githubAPIBase        string
	)
	fs.StringVar(&artifactsDir, "artifacts-dir", os.Getenv("ART_DIR"), "directory containing downloaded pr-gate-meta.json, pr-gate.json, and pr-gate.md")
	fs.StringVar(&dcredactFlag, "dcredact", os.Getenv("DCREDACT_PATH"), "path to trusted dcredact binary for fail-closed egress scrubbing (must be outside workspace/repo)")
	fs.StringVar(&githubRepository, "github-repository", os.Getenv("GITHUB_REPOSITORY"), "owner/repo")
	fs.StringVar(&baseRepoIDFlag, "base-repo-id", os.Getenv("GITHUB_REPO_ID"), "numeric base repository ID")
	fs.StringVar(&workflowRunHeadSHA, "workflow-run-head-sha", os.Getenv("WORKFLOW_RUN_HEAD_SHA"), "40-hex workflow_run.head_sha")
	fs.StringVar(&workflowRunHeadIDStr, "workflow-run-head-repo-id", os.Getenv("WORKFLOW_RUN_HEAD_REPO_ID"), "numeric workflow_run.head_repository.id")
	fs.BoolVar(&superseded, "superseded", os.Getenv("ANALYSIS_SUPERSEDED") == "true", "the analysis found the pull request closed or updated; post an error status only")
	fs.StringVar(&analysisResult, "analysis-result", os.Getenv("ANALYSIS_RESULT"), "result of the analysis job (e.g. success, failure)")
	fs.StringVar(&githubAPIBase, "github-api-base", os.Getenv("GITHUB_API_URL"), "GitHub REST API base URL")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: unexpected positional argument(s): %s", strings.Join(fs.Args(), " ")))
		return prgate.ExitUsage
	}

	dcredactPath := strings.TrimSpace(dcredactFlag)
	if dcredactPath == "" {
		emitWorkflowError("DevCouncil PR Gate: --dcredact is required")
		return prgate.ExitError
	}
	var untrustedRoots []string
	if ws := strings.TrimSpace(os.Getenv("GITHUB_WORKSPACE")); ws != "" {
		untrustedRoots = append(untrustedRoots, ws)
	}
	if art := strings.TrimSpace(artifactsDir); art != "" {
		untrustedRoots = append(untrustedRoots, art)
	}
	cwd, _ := os.Getwd()
	scrubber, err := redact.ResolveStrict(redact.StrictOptions{
		Root:                cwd,
		ExplicitPath:        dcredactPath,
		ExtraUntrustedRoots: untrustedRoots,
		AllowLocalFallback:  false,
	})
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: required dcredact binary could not be resolved: " + err.Error())
		return prgate.ExitError
	}

	owner, repoName, err := prgate.SplitRepository(githubRepository)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: " + err.Error())
		return prgate.ExitError
	}
	baseRepoID, err := parsePositiveInt64(baseRepoIDFlag)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: invalid base repository id")
		return prgate.ExitError
	}
	wrHeadRepoID, err := parsePositiveInt64(workflowRunHeadIDStr)
	if err != nil {
		emitWorkflowError("DevCouncil PR Gate: invalid workflow_run.head_repository.id")
		return prgate.ExitError
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	client := &prgate.GitHubClient{
		APIBase:  githubAPIBase,
		Token:    githubTokenFromEnv(),
		Scrubber: scrubber,
	}
	if err := prgate.ValidateAndPostArtifacts(ctx, client, prgate.PostConfig{
		ArtifactsDir:          artifactsDir,
		Owner:                 owner,
		Repo:                  repoName,
		BaseRepoID:            baseRepoID,
		WorkflowRunHeadSHA:    workflowRunHeadSHA,
		WorkflowRunHeadRepoID: wrHeadRepoID,
		AnalysisResult:        analysisResult,
		Superseded:            superseded,
		Scrubber:              scrubber,
		Warn:                  emitWorkflowWarning,
	}); errors.Is(err, prgate.ErrPullRequestSuperseded) {
		emitWorkflowNotice("DevCouncil PR Gate: result not posted; not a pass: " + err.Error())
		return 0
	} else if err != nil {
		emitWorkflowError(err.Error())
		return prgate.ExitError
	}
	return 0
}

func emitWorkflowError(msg string) {
	fmt.Fprintln(os.Stderr, gitrev.Annotate("error", msg))
}

func emitWorkflowWarning(msg string) {
	fmt.Fprintln(os.Stderr, gitrev.Annotate("warning", msg))
}

func emitWorkflowNotice(msg string) {
	fmt.Fprintln(os.Stderr, gitrev.Annotate("notice", msg))
}

func githubTokenFromEnv() string {
	if tok := strings.TrimSpace(os.Getenv("GITHUB_TOKEN")); tok != "" {
		return tok
	}
	return strings.TrimSpace(os.Getenv("GH_TOKEN"))
}

func resolveRealPath(p string) (string, error) {
	abs, err := filepath.Abs(p)
	if err != nil {
		return "", err
	}
	resolved, err := filepath.EvalSymlinks(abs)
	if err != nil {
		return "", err
	}
	return filepath.Clean(resolved), nil
}

const maxPrecomputedVerifyBytes = 32 << 20 // 32 MiB

func isPathWithinRoot(root, candidate string) bool {
	rel, err := filepath.Rel(root, candidate)
	if err != nil {
		return false
	}
	return rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator)))
}

func ensurePathStrictlyOutsideRepo(root, candidate string) error {
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return fmt.Errorf("resolve repository root %q: %w", root, err)
	}
	absRoot = filepath.Clean(absRoot)
	absCand, err := filepath.Abs(candidate)
	if err != nil {
		return fmt.Errorf("resolve --precomputed-verify-json %q: %w", candidate, err)
	}
	absCand = filepath.Clean(absCand)
	if isPathWithinRoot(absRoot, absCand) {
		return fmt.Errorf("refusing --precomputed-verify-json %q inside repository under analysis", candidate)
	}
	resolvedRoot, rootErr := filepath.EvalSymlinks(absRoot)
	if rootErr != nil {
		resolvedRoot = absRoot
	} else {
		resolvedRoot = filepath.Clean(resolvedRoot)
	}
	if isPathWithinRoot(resolvedRoot, absCand) {
		return fmt.Errorf("refusing --precomputed-verify-json %q inside repository under analysis", candidate)
	}
	if resolvedCand, candErr := filepath.EvalSymlinks(absCand); candErr == nil {
		resolvedCand = filepath.Clean(resolvedCand)
		if isPathWithinRoot(absRoot, resolvedCand) || isPathWithinRoot(resolvedRoot, resolvedCand) {
			return fmt.Errorf("refusing --precomputed-verify-json %q inside repository under analysis", candidate)
		}
	}
	return nil
}

func loadPrecomputedVerifyHandoff(
	root string,
	rawPath string,
	wantBaseSHA string,
	wantMergeBaseSHA string,
	wantHeadSHA string,
	wantGateMode string,
) (verify.RangeResult, error) {
	trimmed := strings.TrimSpace(rawPath)
	if trimmed == "" {
		return verify.RangeResult{}, errors.New("--precomputed-verify-json path is empty")
	}
	if err := ensurePathStrictlyOutsideRepo(root, trimmed); err != nil {
		return verify.RangeResult{}, err
	}
	resolvedPath, err := resolveRealPath(trimmed)
	if err != nil {
		return verify.RangeResult{}, fmt.Errorf("resolve --precomputed-verify-json %q: %w", rawPath, err)
	}
	if err := ensurePathStrictlyOutsideRepo(root, resolvedPath); err != nil {
		return verify.RangeResult{}, err
	}
	info, err := os.Stat(resolvedPath)
	if err != nil {
		return verify.RangeResult{}, fmt.Errorf("stat --precomputed-verify-json %q: %w", rawPath, err)
	}
	if info.IsDir() {
		return verify.RangeResult{}, fmt.Errorf("refusing --precomputed-verify-json directory %q", rawPath)
	}

	f, err := os.Open(resolvedPath)
	if err != nil {
		return verify.RangeResult{}, fmt.Errorf("open --precomputed-verify-json %q: %w", rawPath, err)
	}
	defer f.Close()

	raw, err := io.ReadAll(io.LimitReader(f, maxPrecomputedVerifyBytes+1))
	if err != nil {
		return verify.RangeResult{}, fmt.Errorf("read --precomputed-verify-json %q: %w", rawPath, err)
	}
	if len(raw) > maxPrecomputedVerifyBytes {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json exceeds maximum allowed size (%d bytes)", maxPrecomputedVerifyBytes)
	}

	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	var handoff verify.PrecomputedRangeHandoff
	if err := dec.Decode(&handoff); err != nil {
		return verify.RangeResult{}, fmt.Errorf("decode --precomputed-verify-json: %w", err)
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return verify.RangeResult{}, errors.New("decode --precomputed-verify-json: unexpected trailing JSON data")
	}

	if !gitrev.IsSHA40(handoff.BaseSHA) || handoff.BaseSHA != wantBaseSHA {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json base_sha mismatch: got %q, want %q", handoff.BaseSHA, wantBaseSHA)
	}
	if !gitrev.IsSHA40(handoff.MergeBaseSHA) || handoff.MergeBaseSHA != wantMergeBaseSHA {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json merge_base_sha mismatch: got %q, want %q", handoff.MergeBaseSHA, wantMergeBaseSHA)
	}
	if !gitrev.IsSHA40(handoff.HeadSHA) || handoff.HeadSHA != wantHeadSHA {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json head_sha mismatch: got %q, want %q", handoff.HeadSHA, wantHeadSHA)
	}
	if handoff.GateMode != wantGateMode {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json gate_mode mismatch: got %q, want %q", handoff.GateMode, wantGateMode)
	}
	if handoff.Result.BaseSHA != wantMergeBaseSHA {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json result.base_sha mismatch: got %q, want %q", handoff.Result.BaseSHA, wantMergeBaseSHA)
	}
	if handoff.Result.HeadSHA != wantHeadSHA {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json result.head_sha mismatch: got %q, want %q", handoff.Result.HeadSHA, wantHeadSHA)
	}
	if handoff.Result.GateMode != wantGateMode {
		return verify.RangeResult{}, fmt.Errorf("--precomputed-verify-json result.gate_mode mismatch: got %q, want %q", handoff.Result.GateMode, wantGateMode)
	}
	if strings.TrimSpace(handoff.Result.Status) == "" {
		return verify.RangeResult{}, errors.New("--precomputed-verify-json missing result.status")
	}
	return handoff.Result, nil
}

func ensureOutsideDirs(target string, forbiddenRoots []string) (string, error) {
	resolved, err := resolveRealPath(target)
	if err != nil {
		return "", fmt.Errorf("resolve binary path %q: %w", target, err)
	}
	for _, root := range forbiddenRoots {
		if root == "" {
			continue
		}
		rel, err := filepath.Rel(root, resolved)
		if err != nil {
			continue
		}
		if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
			return "", fmt.Errorf("binary path %q resolves inside GITHUB_WORKSPACE or repo under analysis", target)
		}
	}
	return resolved, nil
}

func isExecutableFile(path string) bool {
	info, err := os.Stat(path)
	if err != nil || info.IsDir() {
		return false
	}
	return info.Mode()&0o111 != 0
}

func parseStrictBool(raw string) (bool, error) {
	switch strings.TrimSpace(raw) {
	case "true":
		return true, nil
	case "false":
		return false, nil
	default:
		return false, fmt.Errorf("invalid boolean %q", raw)
	}
}

func parseEnforceCoverage(raw, mode, coveragePath string) (bool, error) {
	switch strings.TrimSpace(raw) {
	case "auto":
		return mode == "enforce" && strings.TrimSpace(coveragePath) != "", nil
	case "true":
		return true, nil
	case "false":
		return false, nil
	default:
		return false, fmt.Errorf("invalid enforce-coverage %q", raw)
	}
}

func parseMinCoverageRatio(raw string) (float64, error) {
	v, err := strconv.ParseFloat(strings.TrimSpace(raw), 64)
	if err != nil || math.IsNaN(v) || math.IsInf(v, 0) || v < 0.0 || v > 1.0 {
		return 0, fmt.Errorf("invalid min-coverage-ratio %q", raw)
	}
	return v, nil
}

func parsePositiveInt64(raw string) (int64, error) {
	v, err := strconv.ParseInt(strings.TrimSpace(raw), 10, 64)
	if err != nil || v <= 0 {
		return 0, fmt.Errorf("invalid positive integer %q", raw)
	}
	return v, nil
}

func parsePositiveInt(raw string) (int, error) {
	v, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil || v <= 0 {
		return 0, fmt.Errorf("invalid positive integer %q", raw)
	}
	return v, nil
}

func writeGitHubOutput(path string, pairs [][2]string) error {
	if strings.TrimSpace(path) == "" {
		return nil
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return err
	}
	var werr error
	for _, kv := range pairs {
		val := strings.NewReplacer("\r", "", "\n", "").Replace(kv[1])
		if _, err := fmt.Fprintf(f, "%s=%s\n", kv[0], val); err != nil {
			werr = err
			break
		}
	}
	return errors.Join(werr, f.Close())
}

func appendGitHubSummary(path string, content []byte) error {
	if strings.TrimSpace(path) == "" {
		return nil
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return err
	}
	_, werr := f.Write(content)
	return errors.Join(werr, f.Close())
}

const (
	manviReviewExitOK              = 0
	manviReviewExitChangesRequired = 10
	manviReviewExitNeedsReview     = 11
)

type manviReviewActionOptions struct {
	ManviBin    string
	DevmapBin   string
	DCVerifyBin string
	DCRedactBin string
	Scrubber    *redact.Scrubber
	RepoRoot    string
	BaseSHA     string
	HeadSHA     string
	AllowEgress string
	Timeout     time.Duration

	// What Manvi is told about the pull request; all optional.
	Repository  string
	PRNumber    int
	Title       string
	Description string

	// Progress, when non-nil, follows how far the review has got.
	Progress *prGateProgress
}

// runManviReviewAction invokes `manvi review --json --refresh-devmap-index`
// directly (no separate harness), bounds output to MaxReviewArtifactBytes,
// accepts Manvi structured review exit codes (0, 10, 11), scrubs the JSON
// artifact fail-closed via ScrubStructured, and parses the resulting review
// request.
func runManviReviewAction(ctx context.Context, opts manviReviewActionOptions) (*prgate.PullRequestReviewRequest, []byte, prgate.ThreadReconciliationScope, int, error) {
	if strings.TrimSpace(opts.ManviBin) == "" {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, errors.New("manvi binary path is empty")
	}
	timeout := opts.Timeout
	if timeout <= 0 {
		timeout = defaultPRGateReviewTimeout
	}
	env := filterOutEnvKeys(os.Environ(),
		"MANVI_MAP_BINARY",
		"MANVI_VERIFY_BINARY",
		"MANVI_REDACT_BINARY",
		"DEVMAP_BIN",
		"DCREDACT_BIN",
		"GITHUB_TOKEN",
		"GH_TOKEN",
		manviProgressFileEnv,
		// Older versions of action.yml set these two for their own script. Manvi
		// does not start with a MANVI_ variable that it does not know.
		"MANVI_BIN",
		"MANVI_ALLOW_EGRESS",
	)
	if opts.DevmapBin != "" {
		env = append(env, "MANVI_MAP_BINARY="+opts.DevmapBin)
	}
	if opts.DCVerifyBin != "" {
		env = append(env, "MANVI_VERIFY_BINARY="+opts.DCVerifyBin)
	}
	if opts.DCRedactBin != "" {
		env = append(env, "MANVI_REDACT_BINARY="+opts.DCRedactBin)
	}
	// Before the review's own time starts. Without an answer the review runs as it
	// does with the oldest Manvi.
	has, err := probeManviOptions(ctx, opts.ManviBin, opts.RepoRoot, env, manviHelpTimeout)
	if ctx.Err() != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, errors.New("the run was cancelled")
	}
	if err != nil {
		fmt.Fprintf(os.Stderr, "devcouncil pr-gate: reviewing without Manvi's optional settings (the review is not affected): %v\n", err)
	}
	reviewCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	args := []string{
		"review",
		"--checkout", opts.RepoRoot,
		"--base", opts.BaseSHA,
		"--head", opts.HeadSHA,
		"--json",
		"--refresh-devmap-index",
	}
	args = append(args, manviOptionalArgs(opts, timeout, has)...)
	if egress := strings.TrimSpace(opts.AllowEgress); egress != "" {
		args = append(args, "--allow-egress", egress)
	}

	cmd := exec.CommandContext(reviewCtx, opts.ManviBin, args...)
	cmd.Dir = opts.RepoRoot
	if opts.Progress != nil && has[manviProgressFileEnv] {
		following, err := followManviProgress(opts.RepoRoot, opts.Progress.limits.pollEvery, opts.Progress.agent)
		if err != nil {
			opts.Progress.logError(err)
		} else {
			defer following.close()
			env = append(env, manviProgressFileEnv+"="+following.path)
		}
	}
	cmd.Env = env
	proc.EnforceSubprocessInvariants(cmd)

	stdout := &proc.CappedBuffer{Limit: int(prgate.MaxReviewArtifactBytes)}
	stderr := &proc.CappedBuffer{Limit: 64 * 1024}
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	err, timedOut := proc.RunBoundedWithCleanup(reviewCtx, cmd.Run)
	if timedOut {
		if ctx.Err() != nil {
			return nil, nil, prgate.ThreadReconciliationScope{}, 0, errors.New("the run was cancelled")
		}
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("timed out after %s", timeout)
	}
	if stdout.Overflowed() {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("review JSON output exceeded %d bytes", prgate.MaxReviewArtifactBytes)
	}
	manviExitCode := manviReviewExitOK
	if err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) &&
			(exitErr.ExitCode() == manviReviewExitChangesRequired || exitErr.ExitCode() == manviReviewExitNeedsReview) {
			manviExitCode = exitErr.ExitCode()
		} else {
			msg := strings.TrimSpace(stderr.String())
			if msg != "" {
				if len(msg) > 400 {
					msg = msg[:400] + "..."
				}
				return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("exit error: %w (%s)", err, msg)
			}
			return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("exit error: %w", err)
		}
	}
	if !gitrev.IsSHA40(opts.HeadSHA) {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("pr-review.json head_sha %q is not a valid 40-hex SHA", opts.HeadSHA)
	}
	raw := stdout.Bytes()
	rawArt, parseErr := decodeRawManviReviewArtifact(raw)
	if parseErr != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, parseErr
	}
	if reviewedHeadSHA := strings.TrimSpace(rawArt.ReviewedHeadSHA); reviewedHeadSHA != "" && reviewedHeadSHA != opts.HeadSHA {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("pr-review.json reviewed_head_sha %q does not match head %q", reviewedHeadSHA, opts.HeadSHA)
	}
	scrubbedRaw, scrubErr := scrubManviReviewArtifact(reviewCtx, opts.Scrubber, raw)
	if scrubErr != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, scrubErr
	}
	scrubbedArt, parseErr := decodeRawManviReviewArtifact(scrubbedRaw)
	if parseErr != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, parseErr
	}
	if scrubbedHeadSHA := strings.TrimSpace(scrubbedArt.ReviewedHeadSHA); scrubbedHeadSHA != "" && scrubbedHeadSHA != opts.HeadSHA {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("pr-review.json reviewed_head_sha %q does not match head %q", scrubbedHeadSHA, opts.HeadSHA)
	}
	event := "COMMENT"
	if manviExitCode == manviReviewExitChangesRequired {
		event = "REQUEST_CHANGES"
	}
	v1Art := prgate.PRReviewArtifact{
		Schema:             prgate.ReviewSchemaVersion,
		HeadSHA:            opts.HeadSHA,
		Event:              event,
		Body:               scrubbedArt.Summary,
		Comments:           scrubbedArt.Comments,
		IncrementalFromSHA: scrubbedArt.IncrementalFromSHA,
		FilesReviewed:      scrubbedArt.FilesReviewed,
		UnanchoredFindings: scrubbedArt.UnanchoredFindings,
		ReviewRecord:       scrubbedArt.ReviewRecord,
		FilesOmitted:       scrubbedArt.FilesOmitted,
		FilesSkipped:       scrubbedArt.FilesSkipped,
		FindingsOverCap:    scrubbedArt.FindingsOverCap,
		ReviewersAtCap:     scrubbedArt.ReviewersAtCap,
		Degraded:           scrubbedArt.Degraded,
	}
	v1Bytes, marshalErr := prgate.MarshalPRReviewArtifact(v1Art)
	if marshalErr != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("encode pr-review.json: %w", marshalErr)
	}
	if int64(len(v1Bytes)) > prgate.MaxReviewArtifactBytes {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("review JSON output exceeded %d bytes", prgate.MaxReviewArtifactBytes)
	}
	req, v1HeadSHA, scope, parseErr := prgate.ParseManviReviewArtifactWithScope(v1Bytes, opts.HeadSHA,
		headSourceLine(reviewCtx, opts.RepoRoot, opts.HeadSHA))
	if parseErr != nil {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, parseErr
	}
	if v1HeadSHA != opts.HeadSHA {
		return nil, nil, prgate.ThreadReconciliationScope{}, 0, fmt.Errorf("pr-review.json head_sha %q does not match head %q", v1HeadSHA, opts.HeadSHA)
	}
	return &req, v1Bytes, scope, manviExitCode, nil
}

func decodeRawManviReviewArtifact(raw []byte) (prgate.ManviReviewArtifact, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return prgate.ManviReviewArtifact{}, errors.New("malformed pr-review.json")
	}
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(trimmed, &obj); err != nil || obj == nil {
		return prgate.ManviReviewArtifact{}, errors.New("malformed pr-review.json")
	}
	var art prgate.ManviReviewArtifact
	if err := json.Unmarshal(trimmed, &art); err != nil {
		return prgate.ManviReviewArtifact{}, fmt.Errorf("malformed pr-review.json: %w", err)
	}
	return art, nil
}

// headSourceLine returns a lookup of lines in headSHA. It reads the commit, not
// the working tree, which the review may have changed. A line that cannot be read
// is "", which only costs a suggested patch its commit button.
func headSourceLine(ctx context.Context, repoRoot, headSHA string) func(path string, line int) string {
	const maxSourceBytes = 2 << 20
	git, sessionErr := proc.NewGitSession(repoRoot)
	files := map[string][]string{}
	return func(path string, line int) string {
		if sessionErr != nil || !gitrev.IsSHA40(headSHA) || gitrev.CheckRepoPath(path) != nil {
			return ""
		}
		lines, seen := files[path]
		if !seen && len(files) < prgate.MaxPullRequestReviewComments {
			out, err := gitrev.SessionRunner{Session: git, Limit: maxSourceBytes}.Output(ctx, repoRoot, "git", "cat-file", "blob", headSHA+":"+path)
			if err == nil {
				lines = strings.Split(string(out), "\n")
			}
			files[path] = lines
		}
		if line < 1 || line > len(lines) {
			return ""
		}
		return lines[line-1]
	}
}

func scrubManviReviewArtifact(ctx context.Context, scrubber *redact.Scrubber, raw []byte) ([]byte, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var payload map[string]any
	if err := dec.Decode(&payload); err != nil {
		return nil, fmt.Errorf("decode pr-review.json for redaction: %w", err)
	}
	if err := scrubber.ScrubStructured(ctx, &payload, redact.StructuredOptions{}); err != nil {
		return nil, err
	}
	var scrubbed bytes.Buffer
	enc := json.NewEncoder(&scrubbed)
	enc.SetEscapeHTML(false) // see prgate.MarshalPRReviewArtifact
	if err := enc.Encode(payload); err != nil {
		return nil, fmt.Errorf("encode scrubbed pr-review.json: %w", err)
	}
	return scrubbed.Bytes(), nil
}

func filterOutEnvKeys(environ []string, keys ...string) []string {
	drop := make(map[string]struct{}, len(keys))
	for _, k := range keys {
		drop[k] = struct{}{}
	}
	out := make([]string, 0, len(environ))
	for _, entry := range environ {
		k, _, ok := strings.Cut(entry, "=")
		if ok {
			if _, shouldDrop := drop[k]; shouldDrop {
				continue
			}
		}
		out = append(out, entry)
	}
	return out
}
