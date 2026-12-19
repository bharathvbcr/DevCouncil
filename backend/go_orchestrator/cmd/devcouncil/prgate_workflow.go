package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

type prGateEvalOptions struct {
	Root            string
	BaseSHA         string
	HeadSHA         string
	Mode            string
	DevmapFlag      string
	DCVerifyFlag    string
	DCRedactFlag    string
	Format          string
	JSONOut         string
	MarkdownOut     string
	SARIFOut        string
	EmitAnnotations bool
	BuildIndex      bool
	CoveragePath    string
	Timeout         time.Duration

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
}

func evaluateAndEmitPRGate(ctx context.Context, opts prGateEvalOptions) (prgate.Report, int) {
	if opts.Mode == "off" {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    "off",
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
		})
		if err := emitPRGateOutputs(ctx, rep, nil, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return rep, prgate.ExitError
		}
		return rep, rep.ExitCode
	}

	// Resolve optional dcredact egress scrubber outside repository.
	// If --dcredact (or DCREDACT_BIN) is explicitly passed and missing, inside
	// the repo, or fails during scrubbing, fail closed with ExitError.
	scrubber, dcredactErr := resolvePRGateDCRedact(opts.Root, opts.DCRedactFlag)
	if dcredactErr != nil {
		console.Errorf("pr-gate: %v\n", dcredactErr)
		return prgate.Report{Outcome: prgate.OutcomeError, ExitCode: prgate.ExitError}, prgate.ExitError
	}

	git, gitSessErr := proc.NewGitSession(opts.Root)
	if gitSessErr != nil {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    opts.Mode,
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
			Range: verify.RunRange(ctx, verify.RangeInput{
				Root:     opts.Root,
				BaseSHA:  opts.BaseSHA,
				HeadSHA:  opts.HeadSHA,
				GateMode: opts.Mode,
				GitErr:   gitSessErr,
			}),
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return rep, prgate.ExitError
		}
		return rep, rep.ExitCode
	}

	actualHead, headErr := gitrev.ResolveRevSession(ctx, git, "HEAD")
	if headErr != nil {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    opts.Mode,
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
			Range: verify.RunRange(ctx, verify.RangeInput{
				Root:     opts.Root,
				BaseSHA:  opts.BaseSHA,
				HeadSHA:  opts.HeadSHA,
				GateMode: opts.Mode,
				GitErr:   fmt.Errorf("resolve HEAD: %w", headErr),
			}),
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return rep, prgate.ExitError
		}
		return rep, rep.ExitCode
	}

	headSHA := opts.HeadSHA
	if headSHA == "" {
		headSHA = actualHead
	}
	if actualHead != headSHA {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:             opts.Mode,
			BaseSHA:          opts.BaseSHA,
			HeadSHA:          headSHA,
			CheckoutMismatch: true,
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return rep, prgate.ExitError
		}
		return rep, rep.ExitCode
	}

	mergeBaseSHA, mbErr := gitrev.MergeBaseSession(ctx, git, opts.BaseSHA, headSHA)

	var state verify.RangeState
	var rangeGitErr error
	if mbErr != nil {
		rangeGitErr = fmt.Errorf("merge-base(%s, %s): %w", opts.BaseSHA, headSHA, mbErr)
	} else {
		state, rangeGitErr = verify.CollectRangeState(ctx, opts.Root, mergeBaseSHA, headSHA)
	}

	// Resolve dcverify strictly outside the repository under analysis.
	rigorClient, dcverifyErr := resolvePRGateDCVerify(opts.Root, opts.DCVerifyFlag)
	if dcverifyErr != nil {
		// Pass nil client so verify.RunRange records dcverify_missing / error
		// (fail closed, no AllowNoRigor).
		rigorClient = nil
	}

	rangeRes := verify.RunRange(ctx, verify.RangeInput{
		Root:             opts.Root,
		BaseSHA:          mergeBaseSHA,
		HeadSHA:          headSHA,
		GateMode:         opts.Mode,
		State:            state,
		GitErr:           rangeGitErr,
		Rigor:            rigorClient,
		CoveragePath:     opts.CoveragePath,
		EnforceCoverage:  opts.EnforceCoverage,
		MinCoverageRatio: opts.MinCoverageRatio,
	})
	if dcverifyErr != nil && rangeRes.RigorError {
		rangeRes.RigorErrorDetail = dcverifyErr.Error()
	}

	// Run DevMap build (if requested) + blast + breaking-check + diff-check + diagnostics + preview + shape-check on mergeBase..headSHA.
	var (
		blast         *devmap.Blast
		blastErr      error
		diffCheck     *devmap.DiffCheck
		diffCheckErr  error
		previews      []prgate.PreviewCheckResult
		shapeCheck    *devmap.ShapeCheckReport
		shapeCheckErr error
		breaking      *devmap.BreakingCheckReport
		breakingErr   error
	)
	var (
		diag    *devmap.Diagnostics
		diagErr error
	)
	var accessSummary *prgate.AccessProvenanceSummary
	if rangeGitErr != nil {
		blastErr = rangeGitErr
		diffCheckErr = rangeGitErr
		diagErr = rangeGitErr
	} else {
		dmBin, dmErr := resolvePRGateDevmap(opts.Root, opts.DevmapFlag)
		if dmErr != nil {
			blastErr = dmErr
			diffCheckErr = dmErr
			diagErr = dmErr
		} else {
			gateCtx, gateCancel := context.WithTimeout(ctx, opts.Timeout)
			defer gateCancel()

			dm := devmap.New(dmBin, opts.Root)
			dm.Timeout = opts.Timeout
			defer dm.Close()
			if opts.BuildIndex {
				if _, buildErr := dm.Build(gateCtx, opts.Timeout); buildErr != nil {
					blastErr = fmt.Errorf("devmap build: %w", buildErr)
					diffCheckErr = blastErr
					diagErr = blastErr
				}
			}
			if blastErr == nil {
				accessTimeout := prgate.DefaultAccessTimeout
				if opts.Timeout > 0 && opts.Timeout < accessTimeout {
					accessTimeout = opts.Timeout
				}
				perFileTimeout := prGatePreviewPerFileTimeout
				if opts.Timeout > 0 && opts.Timeout < perFileTimeout {
					perFileTimeout = opts.Timeout
				}

				bundle, bundleErr := dm.PRGateBundle(gateCtx, devmap.PRGateBundleOptions{
					Since:               mergeBaseSHA,
					Head:                headSHA,
					DiagnosticPaths:     state.Changed,
					ChangedFiles:        rangeRes.ChangedFiles,
					AccessProvenance:    opts.AccessProvenance,
					AccessMaxSeeds:      prgate.DefaultAccessMaxSeeds,
					AccessTimeout:       accessTimeout,
					PreviewTimeout:      perFileTimeout,
					PreviewMaxFileBytes: prGatePreviewMaxFileBytes,
				})
				switch {
				case bundleErr == nil:
					blast, blastErr = bundle.Blast, bundle.BlastErr
					diffCheck, diffCheckErr = bundle.DiffCheck, bundle.DiffCheckErr
					breaking, breakingErr = bundle.BreakingCheck, bundle.BreakingCheckErr
					diag, diagErr = bundle.Diagnostics, bundle.DiagnosticsErr
					shapeCheck, shapeCheckErr = bundle.ShapeCheck, bundle.ShapeCheckErr
					if len(bundle.Previews) > 0 {
						previews = make([]prgate.PreviewCheckResult, len(bundle.Previews))
						for i, item := range bundle.Previews {
							rep := item.Report
							if rep != nil {
								normalizePRGatePreviewDirection(rep)
							}
							previews[i] = prgate.PreviewCheckResult{
								Path:    item.Path,
								Report:  rep,
								Err:     item.Err,
								Skipped: item.Skipped,
							}
						}
					}
					if opts.AccessProvenance && blastErr == nil && blast != nil {
						if bundle.AccessProvenance != nil {
							accessSummary = &prgate.AccessProvenanceSummary{
								Probed:          bundle.AccessProvenance.Probed,
								Available:       bundle.AccessProvenance.Available,
								SeedsChecked:    bundle.AccessProvenance.SeedsChecked,
								SeedsOmitted:    bundle.AccessProvenance.SeedsOmitted,
								MutatingSeeds:   bundle.AccessProvenance.MutatingSeeds,
								ReadOnlySeeds:   bundle.AccessProvenance.ReadOnlySeeds,
								UnrecordedSites: bundle.AccessProvenance.UnrecordedSites,
								TruncatedWalks:  bundle.AccessProvenance.TruncatedWalks,
							}
						} else if bundle.AccessProvenanceErr != nil {
							accessSummary = &prgate.AccessProvenanceSummary{
								Probed:    true,
								Available: false,
							}
						}
					}
				case errors.Is(bundleErr, devmap.ErrPRGateBundleUnsupported):
					// Start the warm MCP session only after optional index build completes
					// so every fallback PR gate query stage and preview worker shares one fresh session.
					dm.EnableWarmMCPContext(gateCtx)
					blast, blastErr = dm.Blast(gateCtx, mergeBaseSHA)
					diffCheck, diffCheckErr = dm.DiffCheck(gateCtx, mergeBaseSHA)
					breaking, breakingErr = dm.BreakingCheck(gateCtx, mergeBaseSHA, headSHA)
					diag, diagErr = dm.Diagnostics(gateCtx, devmap.DiagnosticsOptions{
						Paths: state.Changed,
					})
					if blastErr == nil {
						previews = runPRGatePreviews(gateCtx, git, dm, mergeBaseSHA, rangeRes.ChangedFiles, blast)
						shapeCheck, shapeCheckErr = dm.ShapeCheck(gateCtx, "")
					}
					if blastErr == nil && blast != nil && opts.AccessProvenance {
						accessSummary = prgate.CollectAccessProvenance(gateCtx, dm, blast.Seeds, prgate.AccessProvenanceOptions{
							Timeout: accessTimeout,
						})
					}
				default:
					blastErr = fmt.Errorf("devmap prgate-bundle: %w", bundleErr)
					diffCheckErr = blastErr
					diagErr = blastErr
				}
			}
		}
	}

	var collisions *prgate.CollisionCheckResult
	if opts.CheckCollisions {
		res := prgate.CheckRemoteClaimCollisions(ctx, git, blast, headSHA, opts.BaseSHA)
		collisions = &res
	}

	repoMap, _ := repomap.LoadForRoot(opts.Root)

	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:                 opts.Mode,
		BaseSHA:              opts.BaseSHA,
		HeadSHA:              headSHA,
		MergeBaseSHA:         mergeBaseSHA,
		Range:                rangeRes,
		Blast:                blast,
		BlastErr:             blastErr,
		DiffCheck:            diffCheck,
		DiffCheckErr:         diffCheckErr,
		Previews:             previews,
		ShapeCheck:           shapeCheck,
		ShapeCheckErr:        shapeCheckErr,
		RepoMap:              repoMap,
		Diagnostics:          diag,
		DiagnosticsErr:       diagErr,
		Breaking:             breaking,
		BreakingErr:          breakingErr,
		AccessProvenance:     accessSummary,
		StrictUnattributed:   opts.StrictUnattributed,
		FullSuiteVerifiedSHA: opts.FullSuiteVerifiedSHA,
		Collisions:           collisions,
	})

	if err := emitPRGateOutputs(ctx, rep, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return rep, prgate.ExitError
	}
	return rep, rep.ExitCode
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
	)

	fs.StringVar(&modeFlag, "mode", "enforce", "gate mode: enforce, advisory, or off")
	fs.StringVar(&reviewModeFlag, "review-mode", "gate-only", "review mode: gate-only or manvi-review (never read from PR tree)")
	fs.StringVar(&manviFlag, "manvi", "", "optional manvi binary path outside workspace/repo (defaults to <bin-dir>/manvi in manvi-review mode)")
	fs.StringVar(&manviAllowEgressFlag, "manvi-allow-egress", "", "optional explicit egress consent value passed to manvi review --allow-egress (never read from PR tree)")
	fs.StringVar(&postReviewFlag, "post-review", "true", "post scrubbed Manvi inline PR review on same-repo PRs in manvi-review mode (true|false)")
	fs.StringVar(&repoFlag, "repo", os.Getenv("GITHUB_WORKSPACE"), "repository directory to analyze")
	fs.StringVar(&workspaceFlag, "workspace", os.Getenv("GITHUB_WORKSPACE"), "GITHUB_WORKSPACE directory for untrusted-path checks")
	fs.StringVar(&binDirFlag, "bin-dir", "", "directory outside workspace/repo containing devmap, dcverify, and optional dcredact")
	fs.StringVar(&dcredactFlag, "dcredact", "", "optional dcredact binary path outside workspace/repo")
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

	if strings.TrimSpace(repoFlag) == "" {
		emitWorkflowError("devcouncil pr-gate: repo directory does not exist")
		return prgate.ExitUsage
	}
	repoInfo, err := os.Stat(repoFlag)
	if err != nil || !repoInfo.IsDir() {
		emitWorkflowError("devcouncil pr-gate: repo directory does not exist")
		return prgate.ExitUsage
	}
	repoReal, err := resolveRealPath(repoFlag)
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

		if strings.TrimSpace(dcredactFlag) != "" {
			if !isExecutableFile(dcredactFlag) {
				emitWorkflowError("devcouncil pr-gate: configured dcredact binary is not executable")
				return prgate.ExitError
			}
			resolved, err := ensureOutsideDirs(dcredactFlag, untrustedRoots)
			if err != nil {
				emitWorkflowError("devcouncil pr-gate: " + err.Error())
				return prgate.ExitError
			}
			dcredactBin = resolved
		} else {
			bundled := filepath.Join(binDirReal, "dcredact")
			if isExecutableFile(bundled) {
				resolved, err := ensureOutsideDirs(bundled, untrustedRoots)
				if err != nil {
					emitWorkflowError("devcouncil pr-gate: " + err.Error())
					return prgate.ExitError
				}
				dcredactBin = resolved
			}
		}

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
	// directly (no separate harness) and write bounded `pr-review.json` into outDir.
	var (
		reviewOutPath string
		reviewReq     *prgate.PullRequestReviewRequest
	)
	if mode != "off" && reviewMode == "manvi-review" {
		reviewOut := filepath.Join(outDir, "pr-review.json")
		parsedReq, reviewBytes, revErr := runManviReviewAction(ctx, manviReviewActionOptions{
			ManviBin:    manviBin,
			DevmapBin:   devmapBin,
			DCVerifyBin: dcverifyBin,
			DCRedactBin: dcredactBin,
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
		} else if err := writeFileAtomic(reviewOut, reviewBytes); err != nil {
			emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write pr-review.json: %v", err))
			outcome = prgate.OutcomeError
			exitCode = prgate.ExitError
		} else {
			reviewOutPath = reviewOut
			reviewReq = parsedReq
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
			var scrubber *redact.Scrubber
			if dcredactBin != "" {
				scrubber, err = resolvePRGateDCRedact(repoReal, dcredactBin)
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
			if rep.ShouldPost && postStatus {
				if err := client.CreateCommitStatus(ctx, owner, repoName, headFlag, rep.StatusState, rep.StatusDescription); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			prNumber, _ := parsePositiveInt(prNumberFlag)
			if rep.ShouldPost && postComment && prNumber > 0 && mdText != "" {
				if _, _, err := client.UpsertStickyComment(ctx, owner, repoName, prNumber, mdText); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			if wantPostReview && prNumber > 0 {
				if reqToPost, ok := boundPRGateReviewRequest(*reviewReq); ok {
					if _, err := client.CreatePullRequestReview(ctx, owner, repoName, prNumber, reqToPost); err != nil {
						emitWorkflowError("DevCouncil PR Gate: " + err.Error())
						return prgate.ExitError
					}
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
		githubRepository     string
		baseRepoIDFlag       string
		workflowRunHeadSHA   string
		workflowRunHeadIDStr string
		analysisResult       string
		githubAPIBase        string
	)
	fs.StringVar(&artifactsDir, "artifacts-dir", os.Getenv("ART_DIR"), "directory containing downloaded pr-gate-meta.json, pr-gate.json, and pr-gate.md")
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
		APIBase: githubAPIBase,
		Token:   githubTokenFromEnv(),
	}
	if err := prgate.ValidateAndPostArtifacts(ctx, client, prgate.PostConfig{
		ArtifactsDir:          artifactsDir,
		Owner:                 owner,
		Repo:                  repoName,
		BaseRepoID:            baseRepoID,
		WorkflowRunHeadSHA:    workflowRunHeadSHA,
		WorkflowRunHeadRepoID: wrHeadRepoID,
		AnalysisResult:        analysisResult,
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

type manviReviewActionOptions struct {
	ManviBin    string
	DevmapBin   string
	DCVerifyBin string
	DCRedactBin string
	RepoRoot    string
	BaseSHA     string
	HeadSHA     string
	AllowEgress string
	Timeout     time.Duration
}

// runManviReviewAction invokes `manvi review --json --refresh-devmap-index`
// directly (no separate harness), bounds output to MaxReviewArtifactBytes, and
// parses the resulting review artifact.
func runManviReviewAction(ctx context.Context, opts manviReviewActionOptions) (*prgate.PullRequestReviewRequest, []byte, error) {
	if strings.TrimSpace(opts.ManviBin) == "" {
		return nil, nil, errors.New("manvi binary path is empty")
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
		return nil, nil, fmt.Errorf("timed out after %s", timeout)
	}
	if stdout.Overflowed() {
		return nil, nil, fmt.Errorf("review JSON output exceeded %d bytes", prgate.MaxReviewArtifactBytes)
	}
	if err != nil {
		msg := strings.TrimSpace(stderr.String())
		if msg != "" {
			if len(msg) > 400 {
				msg = msg[:400] + "..."
			}
			return nil, nil, fmt.Errorf("exit error: %w (%s)", err, msg)
		}
		return nil, nil, fmt.Errorf("exit error: %w", err)
	}
	raw := stdout.Bytes()
	req, reviewedHeadSHA, parseErr := prgate.ParseManviReviewArtifact(raw, opts.HeadSHA)
	if parseErr != nil {
		return nil, nil, parseErr
	}
	if reviewedHeadSHA != "" && reviewedHeadSHA != opts.HeadSHA {
		return nil, nil, fmt.Errorf("pr-review.json reviewed_head_sha %q does not match head %q", reviewedHeadSHA, opts.HeadSHA)
	}
	return &req, raw, nil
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
