package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

type prGateEvalOptions struct {
	Root    string
	BaseSHA string
	HeadSHA string
	// LastReviewedSHA, when set, narrows analysis to LastReviewedSHA..HeadSHA
	// (prgate.ResolveDiffScope falls back to the merge base when unusable).
	LastReviewedSHA string
	// LastMergeBaseSHA is the merge base recorded with the review of
	// LastReviewedSHA; the approved head is reused only while it is unchanged.
	LastMergeBaseSHA string
	Mode             string
	DevmapFlag       string
	DCVerifyFlag     string
	DCRedactFlag     string
	Format           string
	JSONOut          string
	MarkdownOut      string
	SARIFOut         string
	EmitAnnotations  bool
	BuildIndex       bool
	CoveragePath     string
	// TestAttestationPath is an optional Go test attestation bound to HeadSHA.
	TestAttestationPath string
	Timeout             time.Duration
	// Branch pr-gate analysis options (access provenance, incomplete-blast
	// waiver, bounded graph enrichment), carried through from the flags.
	AccessProvenance     bool
	AllowIncompleteBlast bool
	GraphEnrich          bool
	BlastDetail          string
	GraphBudget          int
	// StrictUnattributed and FullSuiteVerifiedSHA select the tiered blast
	// policy: outside_every_symbol is Degraded by default (#334), and
	// StrictUnattributed keeps it Degraded even under the
	// --allow-incomplete-blast waiver or the trusted full-suite fallback.
	StrictUnattributed   bool
	FullSuiteVerifiedSHA string

	// EnforceCoverage and MinCoverageRatio come from trusted CLI flags (never
	// the PR tree) and turn on strict diff-coverage enforcement.
	EnforceCoverage  bool
	MinCoverageRatio float64

	// CheckCollisions compares blast seeds against branch symbol claims in
	// refs/notes/waylode-claims on local remote-tracking heads.
	CheckCollisions bool

	// LLMReview is the opt-in Stage 2 multi-persona review, run after the
	// deterministic report is emitted.
	LLMReview prGateLLMReviewOptions
}

// prGateLLMReviewOptions carries the --llm-review flags. The review never runs
// unless Enabled is set and the caller validated a positive BudgetCapUSD.
type prGateLLMReviewOptions struct {
	Enabled         bool
	BedrockRegion   string
	BedrockModel    string
	BedrockTier     string
	BudgetCapUSD    float64
	BudgetLedger    string
	ReviewRecordOut string
	SigningKeyID    string
}

func evaluateAndEmitPRGate(ctx context.Context, opts prGateEvalOptions) (prgate.Report, int) {
	if opts.Mode == "off" {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:        "off",
			BlastDetail: opts.BlastDetail,
			BaseSHA:     opts.BaseSHA,
			HeadSHA:     opts.HeadSHA,
		})
		if err := emitPRGateOutputs(ctx, rep, nil, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return prGateEmitFailed(rep)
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
			return prGateEmitFailed(rep)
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
			return prGateEmitFailed(rep)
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
			return prGateEmitFailed(rep)
		}
		return rep, rep.ExitCode
	}

	// The diff base is the merge base, or the last cleanly reviewed commit when
	// incremental analysis is requested and usable.
	scope, scopeErr := prgate.ResolveDiffScope(ctx, git, opts.BaseSHA, headSHA, opts.LastReviewedSHA, opts.LastMergeBaseSHA)
	mergeBaseSHA := scope.MergeBaseSHA
	diffBaseSHA := scope.DiffBaseSHA

	var state verify.RangeState
	var rangeGitErr error
	if scopeErr != nil {
		rangeGitErr = scopeErr
	} else {
		state, rangeGitErr = verify.CollectRangeState(ctx, opts.Root, diffBaseSHA, headSHA)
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
		BaseSHA:          diffBaseSHA,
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

	// Run DevMap build (if requested) + blast + diff-check on diffBase..headSHA,
	// breaking-check and structural diagnostics on mergeBase..headSHA, plus
	// advisory multi-query structural diagnostics scoped to changed files, then
	// optional bounded graph enrichment over a single warm devmap session.
	//
	// breaking-check and diagnostics always cover the whole PR. An incremental
	// range (the last reviewed head..headSHA) can hide what they look for: a
	// later push can add a caller of a signature an earlier, already-reviewed
	// push changed, which the incremental range shows without the signature
	// change; and a later push can unwire a file, or leave a symbol dead, in a
	// file only an earlier push touched, which a diagnostics query scoped to
	// the incremental changed paths never reports.
	// The per-file preview and API shape-check breaking-change pass runs
	// whenever blast succeeded, alongside the range diff-check. Both can report
	// the same breaking_symbol_removed / breaking_signature_changed /
	// api_shape_mismatch break; prgate.Evaluate reports such a break once (the
	// diff-check finding wins) and keeps any break only one producer saw.
	var (
		blast            *devmap.Blast
		blastErr         error
		diffCheck        *devmap.DiffCheck
		diffCheckErr     error
		previews         []prgate.PreviewCheckResult
		shapeCheck       *devmap.ShapeCheckReport
		shapeCheckErr    error
		breaking         *devmap.BreakingCheckReport
		breakingErr      error
		structuralGaps   []verify.Gap
		structuralReport *verify.StructuralReport
		diag             *devmap.Diagnostics
		diagErr          error
		accessSummary    *prgate.AccessProvenanceSummary
		enrichment       *prgate.GraphEnrichment
	)
	// diagScope is the path scope of the diagnostics query and of its
	// evaluation: the merge-base changed paths. It equals state.Changed unless
	// the run is incremental, when it is listed separately; nil keeps
	// Evaluate's default, the range's changed files.
	var diagScope []string
	var diagScopeErr error
	if rangeGitErr == nil {
		diagScope = state.Changed
		if diffBaseSHA != mergeBaseSHA {
			diagScope, diagScopeErr = prGateChangedPaths(ctx, git, mergeBaseSHA, headSHA)
		}
	}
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

			dm := devmap.NewWarm(dmBin, opts.Root)
			dm.EnableWarmMCPContext(ctx)
			defer func() { _ = dm.Close() }()
			dm.Timeout = opts.Timeout
			dm.Budget = opts.GraphBudget
			if opts.BuildIndex {
				if _, buildErr := dm.Build(gateCtx, opts.Timeout); buildErr != nil {
					blastErr = fmt.Errorf("devmap build: %w", buildErr)
					diffCheckErr = blastErr
					diagErr = blastErr
				}
			}
			if blastErr == nil {
				blast, blastErr = dm.Blast(gateCtx, diffBaseSHA)
				diffCheck, diffCheckErr = dm.DiffCheck(gateCtx, diffBaseSHA)
				breaking, breakingErr = dm.BreakingCheck(gateCtx, mergeBaseSHA, headSHA)
				if diagScopeErr != nil {
					diagErr = diagScopeErr
				} else {
					diag, diagErr = dm.Diagnostics(gateCtx, devmap.DiagnosticsOptions{
						Paths: diagScope,
					})
				}
			}
			if blastErr == nil {
				previews = runPRGatePreviews(gateCtx, git, dm, diffBaseSHA, rangeRes.ChangedFiles, blast)
				shapeCheck, shapeCheckErr = dm.ShapeCheck(gateCtx, "")
			}
			if blastErr == nil && len(rangeRes.ChangedFiles) > 0 {
				gaps, srep := verify.EvaluateStructural(ctx, dm, "", rangeRes.ChangedFiles, verify.StructuralOptions{
					Advisory: true,
				})
				structuralGaps = gaps
				structuralReport = &srep
			}
			if blastErr == nil && blast != nil && opts.AccessProvenance {
				accessTimeout := prgate.DefaultAccessTimeout
				if opts.Timeout > 0 && opts.Timeout < accessTimeout {
					accessTimeout = opts.Timeout
				}
				accessSummary = prgate.CollectAccessProvenance(ctx, dmBin, opts.Root, blast.Seeds, prgate.AccessProvenanceOptions{
					Timeout: accessTimeout,
				})
			}
			if blastErr == nil && blast != nil && opts.GraphEnrich {
				readBase := func(readCtx context.Context, repoPath string) (string, error) {
					if err := gitrev.CheckRepoPath(repoPath); err != nil {
						return "", err
					}
					res, err := git.Run(readCtx, devmap.PreviewMaxSourceBytes+1, "show", diffBaseSHA+":"+repoPath)
					if err != nil {
						return "", err
					}
					if res.Truncated || len(res.Stdout) > devmap.PreviewMaxSourceBytes {
						return "", fmt.Errorf("base file %s exceeds preview source cap", repoPath)
					}
					return string(res.Stdout), nil
				}
				enrichment = prgate.EnrichGraph(ctx, prgate.EnrichInput{
					Client:       dm,
					Blast:        blast,
					Detail:       opts.BlastDetail,
					Budget:       opts.GraphBudget,
					Timeout:      prgate.ComputeEnrichTimeout(opts.Timeout),
					ReadBaseFile: readBase,
				})
			}
		}
	}

	var collisions *prgate.CollisionCheckResult
	if opts.CheckCollisions {
		res := prgate.CheckRemoteClaimCollisions(ctx, git, blast, headSHA, opts.BaseSHA)
		collisions = &res
	}

	repoMap, _ := repomap.LoadForRoot(opts.Root)

	var attestation *verify.TestAttestation
	var attestationErr error
	if opts.TestAttestationPath != "" {
		attestation, attestationErr = verify.LoadTestAttestation(opts.TestAttestationPath)
	}

	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:                 opts.Mode,
		BaseSHA:              opts.BaseSHA,
		HeadSHA:              headSHA,
		MergeBaseSHA:         mergeBaseSHA,
		LastReviewedSHA:      scope.LastReviewedSHA,
		DiffBaseSHA:          diffBaseSHA,
		AnalysisMode:         scope.AnalysisMode,
		FallbackReason:       scope.FallbackReason,
		Range:                rangeRes,
		Blast:                blast,
		BlastErr:             blastErr,
		Previews:             previews,
		ShapeCheck:           shapeCheck,
		ShapeCheckErr:        shapeCheckErr,
		Attestation:          attestation,
		AttestationErr:       attestationErr,
		DiffCheck:            diffCheck,
		DiffCheckErr:         diffCheckErr,
		Diagnostics:          diag,
		DiagnosticsErr:       diagErr,
		DiagnosticsScope:     diagScope,
		Breaking:             breaking,
		BreakingErr:          breakingErr,
		RepoMap:              repoMap,
		StructuralGaps:       structuralGaps,
		Structural:           structuralReport,
		AccessProvenance:     accessSummary,
		AllowIncompleteBlast: opts.AllowIncompleteBlast,
		BlastDetail:          opts.BlastDetail,
		Enrichment:           enrichment,
		StrictUnattributed:   opts.StrictUnattributed,
		FullSuiteVerifiedSHA: opts.FullSuiteVerifiedSHA,
		Collisions:           collisions,
	})

	if err := emitPRGateOutputs(ctx, rep, scrubber, opts.Format, opts.EmitAnnotations, opts.JSONOut, opts.MarkdownOut, opts.SARIFOut, os.Stdout, os.Stderr); err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return prGateEmitFailed(rep)
	}

	// Opt-in Stage 2 multi-persona Bedrock review: NEVER runs unless --llm-review
	// is explicitly supplied with a positive --budget-cap-usd.
	if lr := opts.LLMReview; lr.Enabled && rangeGitErr == nil {
		if err := runOptInPRReview(ctx, git, opts.Root, mergeBaseSHA, headSHA, blast, scrubber, lr.BedrockRegion, lr.BedrockModel, lr.BedrockTier, lr.BudgetCapUSD, lr.BudgetLedger, lr.ReviewRecordOut, lr.SigningKeyID); err != nil {
			console.Errorf("pr-gate: llm-review: %v\n", err)
			return prGateAsError(rep, prGateLLMReviewFailedCode, "devcouncil pr-gate: opt-in LLM review failed")
		}
	}
	return rep, rep.ExitCode
}

const (
	// prGateEmitFailedCode marks a report whose output files or stdout could
	// not be written; any markdown left on disk may describe the evaluated
	// outcome rather than this error.
	prGateEmitFailedCode      = "report_emit_failed"
	prGateLLMReviewFailedCode = "llm_review_failed"
)

// prGateEmitFailed rewrites rep after a failed emission so no caller can
// publish the evaluated (possibly successful) state for a run that exits with
// an error.
func prGateEmitFailed(rep prgate.Report) (prgate.Report, int) {
	return prGateAsError(rep, prGateEmitFailedCode, "devcouncil pr-gate: report emission failed")
}

// prGateAsError keeps rep's identity and ShouldPost but replaces its outcome,
// exit code and commit-status fields with an error.
func prGateAsError(rep prgate.Report, code, desc string) (prgate.Report, int) {
	rep.Outcome = prgate.OutcomeError
	rep.ExitCode = prgate.ExitError
	rep.StatusState = "error"
	rep.ErrorCode = code
	rep.StatusDescription = desc
	return rep, prgate.ExitError
}

func runPRGateAction(args []string) int {
	// Never allow repo-controlled or ambient env vars to override pinned binaries
	// or weaken fail-closed behavior.
	for _, key := range []string{
		"MANVI_VERIFY_BINARY",
		"DEVMAP_BIN",
		"DCREDACT_BIN",
		"DEVCOUNCIL_ALLOW_NO_DCVERIFY",
	} {
		_ = os.Unsetenv(key)
	}

	fs := flag.NewFlagSet("pr-gate action", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)

	var (
		modeFlag         string
		repoFlag         string
		workspaceFlag    string
		binDirFlag       string
		dcredactFlag     string
		coverageFlag     string
		testAttestFlag   string
		baseFlag         string
		headFlag         string
		buildIndexFlag   string
		timeout          time.Duration
		outDirFlag       string
		postCommentFlag  string
		postStatusFlag   string
		uploadSARIFFlag  string
		relayURL         string
		relayAudience    string
		repoVisibility   string
		repoPrivate      string
		githubRepository string
		githubRepoIDFlag string
		prHeadRepoIDFlag string
		prNumberFlag     string
		githubAPIBase    string
		deferExitCode    bool
	)

	fs.StringVar(&modeFlag, "mode", "enforce", "gate mode: enforce, advisory, or off")
	fs.StringVar(&repoFlag, "repo", os.Getenv("GITHUB_WORKSPACE"), "repository directory to analyze")
	fs.StringVar(&workspaceFlag, "workspace", os.Getenv("GITHUB_WORKSPACE"), "GITHUB_WORKSPACE directory for untrusted-path checks")
	fs.StringVar(&binDirFlag, "bin-dir", "", "directory outside workspace/repo containing devmap, dcverify, and optional dcredact")
	fs.StringVar(&dcredactFlag, "dcredact", "", "optional dcredact binary path outside workspace/repo")
	fs.StringVar(&coverageFlag, "coverage", "", "optional coverage profile path")
	fs.StringVar(&testAttestFlag, "test-attestation", "", "optional Go test attestation JSON path bound to --head")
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

	if mode != "off" {
		if !gitrev.IsSHA40(baseFlag) {
			emitWorkflowError("devcouncil pr-gate: base-sha must be a 40-char lowercase hex SHA")
			return prgate.ExitUsage
		}
		if !gitrev.IsSHA40(headFlag) {
			emitWorkflowError("devcouncil pr-gate: head-sha must be a 40-char lowercase hex SHA")
			return prgate.ExitUsage
		}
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

	// 2. Validate binary directory, required tools, optional dcredact, and coverage path.
	var devmapBin, dcverifyBin, dcredactBin, coverageReal string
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
		// Same option and code path as plain `pr-gate --test-attestation`:
		// evaluateAndEmitPRGate loads it with verify.LoadTestAttestation and
		// prgate.Evaluate applies the head binding and affected-test checks.
		// An empty path means no attestation, which stays fail-closed
		// (attestation_missing) when the blast names affected tests.
		TestAttestationPath: testAttestFlag,
		Timeout:             timeout,
		// Same default as `pr-gate --access-provenance`: the advisory
		// adapter never changes the exit code.
		AccessProvenance: true,
		// Same default as `pr-gate --check-collisions`.
		CheckCollisions: true,
	})

	outcome := rep.Outcome
	if outcome == "" {
		outcome = prgate.OutcomeError
	}
	hasSARIF := false
	if info, err := os.Stat(sarifOut); err == nil && !info.IsDir() {
		hasSARIF = true
	}

	// 4. Write GitHub Job Summary for all PRs (including forks) unless skipped.
	// After a failed emission the markdown on disk (if any) still describes
	// the evaluated outcome, so it is neither summarized nor posted.
	var mdText string
	if mdBytes, err := os.ReadFile(mdOut); err == nil && rep.ErrorCode != prGateEmitFailedCode {
		mdText = string(mdBytes)
		if outcome != prgate.OutcomeSkipped {
			if err := appendGitHubSummary(os.Getenv("GITHUB_STEP_SUMMARY"), mdBytes); err != nil {
				emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write GITHUB_STEP_SUMMARY: %v", err))
				return prgate.ExitError
			}
		}
	}

	// 5. Write GITHUB_OUTPUT. After a failed emission the report files on
	// disk still describe the evaluated outcome, so no report is exported.
	reportJSON, reportMD, reportSARIF := jsonOut, mdOut, sarifOut
	if rep.ErrorCode == prGateEmitFailedCode {
		reportJSON, reportMD, reportSARIF = "", "", ""
		hasSARIF = false
	}
	if err := writeGitHubOutput(os.Getenv("GITHUB_OUTPUT"), [][2]string{
		{"outcome", outcome},
		{"exit_code", strconv.Itoa(exitCode)},
		{"should_post", strconv.FormatBool(rep.ShouldPost)},
		{"status_state", rep.StatusState},
		{"has_sarif", strconv.FormatBool(hasSARIF)},
		{"report_json", reportJSON},
		{"report_markdown", reportMD},
		{"report_sarif", reportSARIF},
	}); err != nil {
		emitWorkflowError(fmt.Sprintf("devcouncil pr-gate: write GITHUB_OUTPUT: %v", err))
		return prgate.ExitError
	}

	// 6. Post commit status and sticky PR comment for same-repo PRs only.
	if rep.ShouldPost && (postComment || postStatus) {
		ghRepoID, _ := parsePositiveInt64(githubRepoIDFlag)
		prHeadRepoID, _ := parsePositiveInt64(prHeadRepoIDFlag)
		if prHeadRepoID <= 0 || ghRepoID <= 0 || prHeadRepoID != ghRepoID {
			fmt.Fprintln(os.Stdout, gitrev.Annotate("notice", "DevCouncil PR Gate: fork pull request detected; skipping PR comment and commit status writes (Job Summary written)."))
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
			client := &prgate.GitHubClient{
				APIBase: githubAPIBase,
				Token:   githubTokenFromEnv(),
			}
			if postStatus {
				if err := client.CreateCommitStatus(ctx, owner, repoName, headFlag, rep.StatusState, rep.StatusDescription); err != nil {
					emitWorkflowError("DevCouncil PR Gate: " + err.Error())
					return prgate.ExitError
				}
			}
			prNumber, _ := parsePositiveInt(prNumberFlag)
			if postComment && prNumber > 0 && mdText != "" {
				if _, _, err := client.UpsertStickyComment(ctx, owner, repoName, prNumber, mdText); err != nil {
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

// prGateChangedPathsLimit caps the merge-base path listing read for an
// incremental run's diagnostics scope; the range state reads its own listing
// under the same 8 MiB bound.
const prGateChangedPathsLimit = 8 << 20

// prGateChangedPaths lists the paths changed in base..head (no rename
// detection, as the range state lists them), sorted. It fails closed: an
// error or a listing cut at the byte cap is returned as an error, never as a
// shorter scope.
func prGateChangedPaths(ctx context.Context, git *proc.GitSession, base, head string) ([]string, error) {
	res, err := git.Run(ctx, prGateChangedPathsLimit, "diff", "--name-only", "-z", "--no-renames", base, head)
	if err != nil {
		return nil, fmt.Errorf("list merge-base changed paths: %w", err)
	}
	if res.Truncated {
		return nil, fmt.Errorf("list merge-base changed paths: output exceeded %d bytes", prGateChangedPathsLimit)
	}
	paths := []string{}
	for _, p := range strings.Split(string(res.Stdout), "\x00") {
		if p != "" {
			paths = append(paths, p)
		}
	}
	sort.Strings(paths)
	return paths, nil
}
