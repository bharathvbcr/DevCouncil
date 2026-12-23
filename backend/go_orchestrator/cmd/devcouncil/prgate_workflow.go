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
	if (opts.MergeTree || opts.MergeQueue) && len(opts.Siblings) > 0 {
		extraEval = func(runCtx context.Context, git *proc.GitSession, mergeBaseSHA, headSHA string, rangeGitErr error, in *prgate.EvalInput) {
			if rangeGitErr != nil {
				return
			}
			mergeTreeSummary, externalConflicts, resolvedSibs := runStandaloneMergeTree(runCtx, opts.Root, git, headSHA, opts.Siblings, opts.MergeTree)
			in.MergeTree = mergeTreeSummary
			if opts.MergeTree {
				in.MergeQueueExternalScope = "target_vs_siblings"
			}
			if opts.MergeQueue {
				dmBin, dmErr := resolvePRGateDevmap(opts.Root, opts.DevmapFlag)
				if dmErr != nil {
					in.MergeQueueErr = dmErr
				} else {
					mqCtx, mqCancel := context.WithTimeout(runCtx, opts.Timeout)
					defer mqCancel()
					in.MergeQueuePlan, in.MergeQueueLabels, in.MergeQueueErr = runStandaloneMergeQueuePlan(
						mqCtx,
						opts.Root,
						git,
						dmBin,
						mergeBaseSHA,
						headSHA,
						resolvedSibs,
						externalConflicts,
						opts.Timeout,
					)
				}
			}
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
	})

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
	fs.StringVar(&mergeQueueFlag, "merge-queue", "false", "run devmap merge-queue-plan across head and sibling refs (true|false)")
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
	})

	outcome := rep.Outcome
	if outcome == "" {
		outcome = prgate.OutcomeError
	}
	hasSARIF := false
	if info, err := os.Stat(sarifOut); err == nil && !info.IsDir() {
		hasSARIF = true
	}

	// 3b. In manvi-review mode, run `manvi review --json --refresh-devmap-index`
	// directly (no separate harness), write bounded `pr-review.json` into outDir,
	// and always emit a dedicated `pr-review-status.json` manifest for the
	// `devcouncil/manvi-review` commit status.
	var (
		reviewOutPath       string
		reviewStatusOutPath string
		reviewReq           *prgate.PullRequestReviewRequest
		reviewStatus        *prgate.PRReviewStatus
	)
	if mode != "off" && reviewMode == "manvi-review" {
		reviewOut := filepath.Join(outDir, "pr-review.json")
		reviewStatusOut := filepath.Join(outDir, "pr-review-status.json")
		rs := prgate.PRReviewStatus{
			Schema:  prgate.ReviewStatusSchemaVersion,
			HeadSHA: headFlag,
		}
		parsedReq, reviewBytes, manviExitCode, revErr := runManviReviewAction(ctx, manviReviewActionOptions{
			ManviBin:    manviBin,
			DevmapBin:   devmapBin,
			DCVerifyBin: dcverifyBin,
			DCRedactBin: dcredactBin,
			Scrubber:    dcredactScrubber,
			RepoRoot:    repoReal,
			BaseSHA:     baseFlag,
			HeadSHA:     headFlag,
			AllowEgress: manviAllowEgressFlag,
			Timeout:     timeout,
		})
		if revErr != nil {
			emitWorkflowError("devcouncil pr-gate: manvi review: " + revErr.Error())
			outcome = prgate.OutcomeError
			exitCode = prgate.ExitError
			rs.Outcome = prgate.OutcomeError
			rs.StatusState = "error"
			rs.StatusDescription = "devcouncil manvi-review: review execution failed"
		} else if err := writeFileAtomic(reviewOut, reviewBytes); err != nil {
			emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write pr-review.json: %v", err))
			outcome = prgate.OutcomeError
			exitCode = prgate.ExitError
			rs.Outcome = prgate.OutcomeError
			rs.StatusState = "error"
			rs.StatusDescription = "devcouncil manvi-review: failed to write review artifact"
		} else {
			reviewOutPath = reviewOut
			reviewReq = parsedReq
			finding := ""
			switch manviExitCode {
			case manviReviewExitChangesRequired:
				finding = "devcouncil manvi-review: manvi review requires changes"
			case manviReviewExitNeedsReview:
				finding = "devcouncil manvi-review: manvi review has a coverage gap; manual review required"
				fmt.Fprintln(os.Stdout, gitrev.Annotate("warning", "DevCouncil PR Gate: manvi review reported needs_review (exit 11): coverage gap detected; manual review required."))
				if strings.TrimSpace(reviewReq.Body) == "" && len(reviewReq.Comments) == 0 {
					reviewReq.Body = "Manvi review reported `needs_review` (coverage gap); manual review is required."
				}
			}
			if finding != "" {
				if mode == "enforce" {
					rs.Outcome = prgate.OutcomeFailure
					rs.StatusState = "failure"
					rs.StatusDescription = finding
					if exitCode == prgate.ExitPass {
						outcome = prgate.OutcomeFailure
						exitCode = prgate.ExitFail
					}
				} else {
					rs.Outcome = prgate.OutcomeSuccess
					rs.StatusState = "success"
					rs.StatusDescription = finding + " (advisory)"
				}
			} else {
				rs.Outcome = prgate.OutcomeSuccess
				rs.StatusState = "success"
				rs.StatusDescription = "devcouncil manvi-review: review completed"
			}
		}
		if statusBytes, err := prgate.MarshalReviewStatus(rs); err != nil {
			emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: marshal pr-review-status.json: %v", err))
			outcome = prgate.OutcomeError
			exitCode = prgate.ExitError
			rs.Outcome = prgate.OutcomeError
			rs.StatusState = "error"
			rs.StatusDescription = "devcouncil manvi-review: failed to encode review status artifact"
		} else if err := writeFileAtomic(reviewStatusOut, statusBytes); err != nil {
			emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write pr-review-status.json: %v", err))
			outcome = prgate.OutcomeError
			exitCode = prgate.ExitError
			rs.Outcome = prgate.OutcomeError
			rs.StatusState = "error"
			rs.StatusDescription = "devcouncil manvi-review: failed to write review status artifact"
		} else {
			reviewStatusOutPath = reviewStatusOut
		}
		reviewStatus = &rs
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
		{"review_status_json", reviewStatusOutPath},
	}); err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write GITHUB_OUTPUT: %v", err))
		return prgate.ExitError
	}

	// 6. Post commit status, sticky PR comment, and optional Manvi inline PR review
	// + dedicated `devcouncil/manvi-review` commit status for same-repo PRs only.
	wantPostReview := mode != "off" && reviewMode == "manvi-review" && postReview && reviewReq != nil
	wantPostReviewStatus := mode != "off" && reviewMode == "manvi-review" && postStatus && reviewStatus != nil
	if (rep.ShouldPost && (postComment || postStatus)) || wantPostReview || wantPostReviewStatus {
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
			failClosedGate := func(desc string) int {
				emitWorkflowError(desc)
				if rep.ShouldPost && postStatus {
					if statusErr := client.CreateCommitStatus(ctx, owner, repoName, headFlag, "error", desc); statusErr != nil {
						emitWorkflowError("DevCouncil PR Gate: " + statusErr.Error())
					}
				}
				if wantPostReviewStatus {
					if statusErr := client.CreateCommitStatusWithContext(ctx, owner, repoName, headFlag, prgate.ManviReviewStatusContext, "error", desc); statusErr != nil {
						emitWorkflowError("DevCouncil PR Gate: " + statusErr.Error())
					}
				}
				return prgate.ExitError
			}
			failClosedReview := func(desc string) int {
				emitWorkflowError(desc)
				if wantPostReviewStatus {
					if statusErr := client.CreateCommitStatusWithContext(ctx, owner, repoName, headFlag, prgate.ManviReviewStatusContext, "error", desc); statusErr != nil {
						emitWorkflowError("DevCouncil PR Gate: " + statusErr.Error())
					}
				}
				return prgate.ExitError
			}
			prNumber, _ := parsePositiveInt(prNumberFlag)
			if rep.ShouldPost && postComment && prNumber > 0 && mdText != "" {
				if _, _, err := client.UpsertStickyComment(ctx, owner, repoName, prNumber, mdText); err != nil {
					return failClosedGate("devcouncil pr-gate: upsert sticky comment failed")
				}
			}
			if rep.ShouldPost && postStatus {
				if err := client.CreateCommitStatus(ctx, owner, repoName, headFlag, rep.StatusState, rep.StatusDescription); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			if wantPostReview && prNumber > 0 {
				if reqToPost, ok := boundPRGateReviewRequest(*reviewReq); ok {
					if reqToPost.CommitID != headFlag {
						return failClosedReview("devcouncil manvi-review: review artifact head_sha does not match head SHA")
					}
					scrubbedReviewReq, err := prgate.ScrubPullRequestReviewRequest(ctx, reqToPost, scrubber)
					if err != nil {
						return failClosedReview("devcouncil manvi-review: review egress scrubbing failed")
					}
					if len(scrubbedReviewReq.Comments) > 0 || scrubbedReviewReq.Body != "" {
						if _, err := client.CreatePullRequestReview(ctx, owner, repoName, prNumber, scrubbedReviewReq); err != nil {
							return failClosedReview("devcouncil manvi-review: failed to post pull request review")
						}
					}
				}
			}
			if wantPostReviewStatus {
				if err := client.CreateCommitStatusWithContext(
					ctx,
					owner,
					repoName,
					headFlag,
					prgate.ManviReviewStatusContext,
					reviewStatus.StatusState,
					reviewStatus.StatusDescription,
				); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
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
		reviewModeFlag       string
		githubRepository     string
		baseRepoIDFlag       string
		workflowRunHeadSHA   string
		workflowRunHeadIDStr string
		analysisResult       string
		githubAPIBase        string
	)
	fs.StringVar(&artifactsDir, "artifacts-dir", os.Getenv("ART_DIR"), "directory containing downloaded pr-gate-meta.json, pr-gate.json, and pr-gate.md")
	fs.StringVar(&dcredactFlag, "dcredact", os.Getenv("DCREDACT_PATH"), "path to trusted dcredact binary for fail-closed egress scrubbing (must be outside workspace/repo)")
	fs.StringVar(&reviewModeFlag, "review-mode", os.Getenv("REVIEW_MODE"), "optional review mode: gate-only or manvi-review")
	fs.StringVar(&githubRepository, "github-repository", os.Getenv("GITHUB_REPOSITORY"), "owner/repo")
	fs.StringVar(&baseRepoIDFlag, "base-repo-id", os.Getenv("GITHUB_REPO_ID"), "numeric base repository ID")
	fs.StringVar(&workflowRunHeadSHA, "workflow-run-head-sha", os.Getenv("WORKFLOW_RUN_HEAD_SHA"), "40-hex workflow_run.head_sha")
	fs.StringVar(&workflowRunHeadIDStr, "workflow-run-head-repo-id", os.Getenv("WORKFLOW_RUN_HEAD_REPO_ID"), "numeric workflow_run.head_repository.id")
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

	reviewMode := strings.TrimSpace(reviewModeFlag)
	if reviewMode == "" {
		reviewMode = "gate-only"
	}
	if reviewMode != "gate-only" && reviewMode != "manvi-review" {
		emitWorkflowError(fmt.Sprintf("DevCouncil PR Gate: invalid review-mode '%s' (expected gate-only or manvi-review)", reviewModeFlag))
		return prgate.ExitUsage
	}

	dcredactPath := strings.TrimSpace(dcredactFlag)
	if dcredactPath == "" {
		emitWorkflowError("DevCouncil PR Gate: --dcredact is required for fail-closed egress scrubbing")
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
		ManviReviewEnabled:    reviewMode == "manvi-review",
		Scrubber:              scrubber,
	}); err != nil {
		emitWorkflowError(err.Error())
		return prgate.ExitError
	}
	return 0
}

func emitWorkflowError(msg string) {
	fmt.Fprintln(os.Stderr, gitrev.Annotate("error", msg))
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
}

// runManviReviewAction invokes `manvi review --json --refresh-devmap-index`
// directly (no separate harness), bounds output to MaxReviewArtifactBytes,
// accepts Manvi structured review exit codes (0, 10, 11), scrubs the JSON
// artifact fail-closed via ScrubStructured, and parses the resulting review
// request.
func runManviReviewAction(ctx context.Context, opts manviReviewActionOptions) (*prgate.PullRequestReviewRequest, []byte, int, error) {
	if strings.TrimSpace(opts.ManviBin) == "" {
		return nil, nil, 0, errors.New("manvi binary path is empty")
	}
	timeout := opts.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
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
	if egress := strings.TrimSpace(opts.AllowEgress); egress != "" {
		args = append(args, "--allow-egress", egress)
	}

	cmd := exec.CommandContext(reviewCtx, opts.ManviBin, args...)
	cmd.Dir = opts.RepoRoot
	env := filterOutEnvKeys(os.Environ(),
		"MANVI_MAP_BINARY",
		"MANVI_VERIFY_BINARY",
		"MANVI_REDACT_BINARY",
		"DEVMAP_BIN",
		"DCREDACT_BIN",
		"GITHUB_TOKEN",
		"GH_TOKEN",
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
	cmd.Env = env
	proc.EnforceSubprocessInvariants(cmd)

	stdout := &proc.CappedBuffer{Limit: int(prgate.MaxReviewArtifactBytes)}
	stderr := &proc.CappedBuffer{Limit: 64 * 1024}
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	err, timedOut := proc.RunBoundedWithCleanup(reviewCtx, cmd.Run)
	if timedOut {
		return nil, nil, 0, fmt.Errorf("timed out after %s", timeout)
	}
	if stdout.Overflowed() {
		return nil, nil, 0, fmt.Errorf("review JSON output exceeded %d bytes", prgate.MaxReviewArtifactBytes)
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
				return nil, nil, 0, fmt.Errorf("exit error: %w (%s)", err, msg)
			}
			return nil, nil, 0, fmt.Errorf("exit error: %w", err)
		}
	}
	raw := stdout.Bytes()
	_, reviewedHeadSHA, parseErr := prgate.ParseManviReviewArtifact(raw, opts.HeadSHA)
	if parseErr != nil {
		return nil, nil, 0, parseErr
	}
	if reviewedHeadSHA != "" && reviewedHeadSHA != opts.HeadSHA {
		return nil, nil, 0, fmt.Errorf("pr-review.json reviewed_head_sha %q does not match head %q", reviewedHeadSHA, opts.HeadSHA)
	}
	scrubbedRaw, scrubErr := scrubManviReviewArtifact(reviewCtx, opts.Scrubber, raw)
	if scrubErr != nil {
		return nil, nil, 0, scrubErr
	}
	req, scrubbedHeadSHA, parseErr := prgate.ParseManviReviewArtifact(scrubbedRaw, opts.HeadSHA)
	if parseErr != nil {
		return nil, nil, 0, parseErr
	}
	if scrubbedHeadSHA != "" && scrubbedHeadSHA != opts.HeadSHA {
		return nil, nil, 0, fmt.Errorf("pr-review.json reviewed_head_sha %q does not match head %q", scrubbedHeadSHA, opts.HeadSHA)
	}
	return &req, scrubbedRaw, manviExitCode, nil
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
	scrubbed, err := json.Marshal(payload)
	if err != nil {
		return nil, fmt.Errorf("encode scrubbed pr-review.json: %w", err)
	}
	return append(scrubbed, '\n'), nil
}

func boundPRGateReviewRequest(req prgate.PullRequestReviewRequest) (prgate.PullRequestReviewRequest, bool) {
	if !gitrev.IsSHA40(req.CommitID) {
		return prgate.PullRequestReviewRequest{}, false
	}
	const maxComments = 50
	comments := make([]prgate.PullRequestReviewComment, 0, len(req.Comments))
	omitted := 0
	for _, c := range req.Comments {
		if err := gitrev.CheckRepoPath(c.Path); err != nil || c.Line <= 0 {
			omitted++
			continue
		}
		body := strings.TrimSpace(c.Body)
		if body == "" {
			omitted++
			continue
		}
		if len(comments) >= maxComments {
			omitted++
			continue
		}
		side := strings.TrimSpace(c.Side)
		if side == "" {
			side = "RIGHT"
		}
		comments = append(comments, prgate.PullRequestReviewComment{
			Path: c.Path,
			Line: c.Line,
			Side: side,
			Body: body,
		})
	}
	summary := strings.TrimSpace(req.Body)
	if len(comments) == 0 && summary == "" {
		return prgate.PullRequestReviewRequest{}, false
	}
	if summary == "" {
		summary = "Manvi automated pull request review."
	}
	if omitted > 0 {
		summary += fmt.Sprintf("\n\n_Note: %d additional review comment(s) were omitted due to limits or invalid paths._", omitted)
	}
	return prgate.PullRequestReviewRequest{
		CommitID: req.CommitID,
		Event:    "COMMENT",
		Body:     summary,
		Comments: comments,
	}, true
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
