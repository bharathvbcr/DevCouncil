package main

import (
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
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/llm/bedrock"
)

func runPRGate(args []string) int {
	fs := flag.NewFlagSet("pr-gate", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)
	fs.Usage = func() {
		console.Errorf(`Usage:
  devcouncil pr-gate --base SHA [--head SHA] [--last-reviewed-sha SHA]
                     [--repo DIR | --project-root DIR]
                     [--mode enforce|advisory|off]
                     [--blast-detail paths|symbols]
                     [--devmap BIN] [--dcverify BIN] [--dcredact BIN]
                     [--format json|markdown|sarif|annotations]
                     [--json-out PATH] [--markdown-out PATH] [--sarif-out PATH]
                     [--annotations] [--build-index=true|false]
                     [--coverage PATH] [--test-attestation PATH] [--timeout 5m]

Exit codes:
  0   passed (or mode=off skipped)
  1   blocked (blocking findings)
  2   error or degraded (could not verify completely; never neutral)
  64  usage error
`)
	}

	var (
		baseFlag            string
		headFlag            string
		lastReviewedFlag    string
		repoFlag            string
		projectRootFlag     string
		modeFlag            string
		devmapFlag          string
		dcverifyFlag        string
		dcredactFlag        string
		formatFlag          string
		jsonOut             string
		markdownOut         string
		sarifOut            string
		emitAnnotations     bool
		buildIndex          bool
		coveragePath        string
		timeout             time.Duration
		llmReview           bool
		bedrockRegion       string
		bedrockModel        string
		bedrockTier         string
		budgetCapUSD        float64
		budgetLedger        string
		reviewRecordOut     string
		signingKeyID        string
		testAttestationPath string
		blastDetailFlag     string
	)
	fs.StringVar(&baseFlag, "base", "", "base commit SHA (40-hex)")
	fs.StringVar(&headFlag, "head", "", "head commit SHA (40-hex; defaults to checked-out HEAD)")
	fs.StringVar(&lastReviewedFlag, "last-reviewed-sha", "", "optional last cleanly reviewed commit SHA (40-hex) for incremental analysis")
	fs.StringVar(&repoFlag, "repo", "", "repository root directory")
	fs.StringVar(&projectRootFlag, "project-root", "", "alias for --repo")
	fs.StringVar(&modeFlag, "mode", "enforce", "gate mode: enforce, advisory, or off (never read from PR tree)")
	fs.StringVar(&blastDetailFlag, "blast-detail", prgate.BlastDetailPaths, "blast summary disclosure tier: paths (default) or symbols (never read from PR tree)")
	fs.StringVar(&devmapFlag, "devmap", "", "devmap binary path (must be outside repository)")
	fs.StringVar(&dcverifyFlag, "dcverify", "", "dcverify binary path (must be outside repository)")
	fs.StringVar(&dcredactFlag, "dcredact", "", "optional dcredact binary path for egress scrubbing (must be outside repository)")
	fs.StringVar(&formatFlag, "format", "json", "stdout format: json, markdown, sarif, or annotations")
	fs.StringVar(&jsonOut, "json-out", "", "write devcouncil.pr_gate/v1 JSON report to PATH")
	fs.StringVar(&markdownOut, "markdown-out", "", "write privacy-safe Markdown summary to PATH")
	fs.StringVar(&sarifOut, "sarif-out", "", "write SARIF 2.1.0 report to PATH")
	fs.BoolVar(&emitAnnotations, "annotations", false, "also print GitHub workflow annotations")
	fs.BoolVar(&buildIndex, "build-index", true, "run devmap build before blast")
	fs.StringVar(&coveragePath, "coverage", "", "optional coverage profile path")
	fs.StringVar(&testAttestationPath, "test-attestation", "", "optional Go test attestation JSON path bound to --head")
	fs.DurationVar(&timeout, "timeout", 5*time.Minute, "timeout for devmap build and blast")
	fs.BoolVar(&llmReview, "llm-review", false, "opt-in multi-persona AWS Bedrock review (deterministic static checks only when false)")
	fs.StringVar(&bedrockRegion, "bedrock-region", "", "AWS Bedrock region (defaults to AWS_REGION or us-east-1)")
	fs.StringVar(&bedrockModel, "bedrock-model", bedrock.DefaultModel, "AWS Bedrock model ID for opt-in multi-persona review")
	fs.StringVar(&bedrockTier, "bedrock-tier", bedrock.ServiceTierFlex, "AWS Bedrock service tier: flex or batch")
	fs.Float64Var(&budgetCapUSD, "budget-cap-usd", 0, "hard USD spend cap required when --llm-review is enabled")
	fs.StringVar(&budgetLedger, "budget-ledger", "", "path to shared schema v3 budget ledger file")
	fs.StringVar(&reviewRecordOut, "review-record-out", "", "write signed dc.ReviewRecord JSON to PATH when --llm-review is enabled")
	fs.StringVar(&signingKeyID, "signing-key-id", "devcouncil-prgate-cli", "key_id recorded on signed dc.ReviewRecord")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		console.Errorf("pr-gate: unexpected positional argument(s): %s\n", strings.Join(fs.Args(), " "))
		return prgate.ExitUsage
	}

	mode, err := verify.NormalizeRangeMode(modeFlag)
	if err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return prgate.ExitUsage
	}

	blastDetail, err := prgate.NormalizeBlastDetail(blastDetailFlag)
	if err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return prgate.ExitUsage
	}

	format := strings.ToLower(strings.TrimSpace(formatFlag))
	switch format {
	case "json", "markdown", "sarif", "annotations":
	default:
		console.Errorf("pr-gate: invalid --format %q (expected json, markdown, sarif, or annotations)\n", formatFlag)
		return prgate.ExitUsage
	}

	if llmReview {
		if budgetCapUSD <= 0 || math.IsNaN(budgetCapUSD) || math.IsInf(budgetCapUSD, 0) {
			console.Errorf("pr-gate: --llm-review requires a positive --budget-cap-usd hard spend cap\n")
			return prgate.ExitUsage
		}
		tier := strings.ToLower(strings.TrimSpace(bedrockTier))
		if tier != bedrock.ServiceTierFlex && tier != bedrock.ServiceTierBatch {
			console.Errorf("pr-gate: --bedrock-tier must be %q or %q (got %q)\n", bedrock.ServiceTierFlex, bedrock.ServiceTierBatch, bedrockTier)
			return prgate.ExitUsage
		}
	}

	if repoFlag != "" && projectRootFlag != "" && repoFlag != projectRootFlag {
		console.Errorf("pr-gate: conflicting --repo and --project-root\n")
		return prgate.ExitUsage
	}
	rawRepo := repoFlag
	if rawRepo == "" {
		rawRepo = projectRootFlag
	}
	var root string
	if rawRepo != "" {
		if strings.Contains(rawRepo, "$") {
			console.Errorf("pr-gate: repository path %q contains an unexpanded shell variable\n", rawRepo)
			return prgate.ExitUsage
		}
		abs, absErr := filepath.Abs(rawRepo)
		if absErr != nil {
			console.Errorf("pr-gate: repository %q: %v\n", rawRepo, absErr)
			return prgate.ExitUsage
		}
		root, err = checkProjectRoot(abs, "--repo")
	} else {
		root, err = projectRoot()
	}
	if err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return prgate.ExitUsage
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	// Mode off: emit skipped report without invoking git, devmap, or dcverify,
	// and never post a commit status.
	if mode == "off" {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:        "off",
			BlastDetail: blastDetail,
			BaseSHA:     baseFlag,
			HeadSHA:     headFlag,
		})
		if err := emitPRGateOutputs(ctx, rep, nil, format, emitAnnotations, jsonOut, markdownOut, sarifOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return prgate.ExitError
		}
		return rep.ExitCode
	}

	// Validate base and head SHAs against strict 40-hex syntax (never option-like
	// or untrusted branch names).
	if !gitrev.IsSHA40(baseFlag) {
		console.Errorf("pr-gate: --base must be a 40-character lowercase hex commit SHA (got %q)\n", baseFlag)
		return prgate.ExitUsage
	}
	if headFlag != "" && !gitrev.IsSHA40(headFlag) {
		console.Errorf("pr-gate: --head must be a 40-character lowercase hex commit SHA (got %q)\n", headFlag)
		return prgate.ExitUsage
	}
	if lastReviewedFlag != "" && !gitrev.IsSHA40(lastReviewedFlag) {
		console.Errorf("pr-gate: --last-reviewed-sha must be a 40-character lowercase hex commit SHA (got %q)\n", lastReviewedFlag)
		return prgate.ExitUsage
	}

	// Resolve optional dcredact egress scrubber outside repository.
	// If --dcredact (or DCREDACT_BIN) is explicitly passed and missing, inside
	// the repo, or fails during scrubbing, fail closed with ExitError.
	scrubber, dcredactErr := resolvePRGateDCRedact(root, dcredactFlag)
	if dcredactErr != nil {
		console.Errorf("pr-gate: %v\n", dcredactErr)
		return prgate.ExitError
	}

	git, gitSessErr := proc.NewGitSession(root)
	if gitSessErr != nil {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    mode,
			BaseSHA: baseFlag,
			HeadSHA: headFlag,
			Range: verify.RunRange(ctx, verify.RangeInput{
				Root:     root,
				BaseSHA:  baseFlag,
				HeadSHA:  headFlag,
				GateMode: mode,
				GitErr:   gitSessErr,
			}),
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, format, emitAnnotations, jsonOut, markdownOut, sarifOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return prgate.ExitError
		}
		return rep.ExitCode
	}

	actualHead, headErr := gitrev.ResolveRevSession(ctx, git, "HEAD")
	if headErr != nil {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    mode,
			BaseSHA: baseFlag,
			HeadSHA: headFlag,
			Range: verify.RunRange(ctx, verify.RangeInput{
				Root:     root,
				BaseSHA:  baseFlag,
				HeadSHA:  headFlag,
				GateMode: mode,
				GitErr:   fmt.Errorf("resolve HEAD: %w", headErr),
			}),
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, format, emitAnnotations, jsonOut, markdownOut, sarifOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return prgate.ExitError
		}
		return rep.ExitCode
	}

	headSHA := headFlag
	if headSHA == "" {
		headSHA = actualHead
	}
	if actualHead != headSHA {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:             mode,
			BaseSHA:          baseFlag,
			HeadSHA:          headSHA,
			CheckoutMismatch: true,
		})
		if err := emitPRGateOutputs(ctx, rep, scrubber, format, emitAnnotations, jsonOut, markdownOut, sarifOut, os.Stdout, os.Stderr); err != nil {
			console.Errorf("pr-gate: %v\n", err)
			return prgate.ExitError
		}
		return rep.ExitCode
	}

	scope, scopeErr := prgate.ResolveDiffScope(ctx, git, baseFlag, headSHA, lastReviewedFlag)
	mergeBaseSHA := scope.MergeBaseSHA
	diffBaseSHA := scope.DiffBaseSHA

	var state verify.RangeState
	var rangeGitErr error
	if scopeErr != nil {
		rangeGitErr = scopeErr
	} else {
		state, rangeGitErr = verify.CollectRangeState(ctx, root, diffBaseSHA, headSHA)
	}

	// Resolve dcverify strictly outside the repository under analysis.
	rigorClient, dcverifyErr := resolvePRGateDCVerify(root, dcverifyFlag)
	if dcverifyErr != nil {
		// Pass nil client so verify.RunRange records dcverify_missing / error
		// (fail closed, no AllowNoRigor).
		rigorClient = nil
	}

	rangeRes := verify.RunRange(ctx, verify.RangeInput{
		Root:         root,
		BaseSHA:      diffBaseSHA,
		HeadSHA:      headSHA,
		GateMode:     mode,
		State:        state,
		GitErr:       rangeGitErr,
		Rigor:        rigorClient,
		CoveragePath: coveragePath,
	})
	if dcverifyErr != nil && rangeRes.RigorError {
		rangeRes.RigorErrorDetail = dcverifyErr.Error()
	}

	// Run DevMap build (if requested) + blast + preview + shape-check on diffBaseSHA..headSHA.
	var (
		blast         *devmap.Blast
		blastErr      error
		previews      []prgate.PreviewCheckResult
		shapeCheck    *devmap.ShapeCheckReport
		shapeCheckErr error
	)
	if rangeGitErr != nil {
		blastErr = rangeGitErr
	} else {
		dmBin, dmErr := resolvePRGateDevmap(root, devmapFlag)
		if dmErr != nil {
			blastErr = dmErr
		} else {
			gateCtx, gateCancel := context.WithTimeout(ctx, timeout)
			defer gateCancel()

			dm := devmap.New(dmBin, root)
			dm.Timeout = timeout
			if buildIndex {
				if _, buildErr := dm.Build(gateCtx, timeout); buildErr != nil {
					blastErr = fmt.Errorf("devmap build: %w", buildErr)
				}
			}
			if blastErr == nil {
				blast, blastErr = dm.Blast(gateCtx, diffBaseSHA)
			}
			if blastErr == nil {
				previews = runPRGatePreviews(gateCtx, git, dm, diffBaseSHA, rangeRes.ChangedFiles, blast)
				shapeCheck, shapeCheckErr = dm.ShapeCheck(gateCtx, "")
			}
		}
	}

	var attestation *verify.TestAttestation
	var attestationErr error
	if testAttestationPath != "" {
		attestation, attestationErr = verify.LoadTestAttestation(testAttestationPath)
	}

	rep := prgate.Evaluate(prgate.EvalInput{
		Mode:            mode,
		BaseSHA:         baseFlag,
		HeadSHA:         headSHA,
		MergeBaseSHA:    mergeBaseSHA,
		LastReviewedSHA: scope.LastReviewedSHA,
		DiffBaseSHA:     diffBaseSHA,
		AnalysisMode:    scope.AnalysisMode,
		FallbackReason:  scope.FallbackReason,
		Range:           rangeRes,
		Blast:           blast,
		BlastErr:        blastErr,
		Previews:        previews,
		ShapeCheck:      shapeCheck,
		ShapeCheckErr:   shapeCheckErr,
		Attestation:     attestation,
		AttestationErr:  attestationErr,
		BlastDetail:     blastDetail,
	})

	if err := emitPRGateOutputs(ctx, rep, scrubber, format, emitAnnotations, jsonOut, markdownOut, sarifOut, os.Stdout, os.Stderr); err != nil {
		console.Errorf("pr-gate: %v\n", err)
		return prgate.ExitError
	}

	// Opt-in Stage 2 multi-persona Bedrock review: NEVER runs unless --llm-review
	// is explicitly supplied with a positive --budget-cap-usd.
	if llmReview && rangeGitErr == nil {
		if err := runOptInPRReview(ctx, git, root, mergeBaseSHA, headSHA, blast, scrubber, bedrockRegion, bedrockModel, bedrockTier, budgetCapUSD, budgetLedger, reviewRecordOut, signingKeyID); err != nil {
			console.Errorf("pr-gate: llm-review: %v\n", err)
			return prgate.ExitError
		}
	}
	return rep.ExitCode
}

func runOptInPRReview(
	ctx context.Context,
	git *proc.GitSession,
	root, mergeBaseSHA, headSHA string,
	blast *devmap.Blast,
	scrubber *redact.Scrubber,
	region, model, tier string,
	budgetCapUSD float64,
	ledgerPath, recordOut, signingKeyID string,
) error {
	diffRes, err := git.Run(ctx, 2<<20, "diff", "--no-color", mergeBaseSHA+".."+headSHA)
	if err != nil {
		return fmt.Errorf("collect git diff: %w", err)
	}
	diffOut := diffRes.Stdout
	if strings.TrimSpace(ledgerPath) == "" {
		ledgerPath = filepath.Join(root, ".devcouncil", "budget-ledger.json")
	}
	capNano := int64(math.Round(budgetCapUSD * 1e9))
	if capNano <= 0 {
		return errors.New("budget cap must be positive")
	}
	runner, err := prreview.NewRunner(prreview.Config{
		Bedrock: bedrock.Config{
			Region:      region,
			ServiceTier: tier,
		},
		Personas:         prreview.DefaultPersonas(model),
		BudgetLedgerPath: ledgerPath,
		BudgetCapNanoUSD: capNano,
		Scrubber:         scrubber,
		SigningKeyID:     signingKeyID,
	})
	if err != nil {
		return err
	}
	res, err := runner.Run(ctx, prreview.ReviewRequest{
		TaskID:      "pr-gate-" + headSHA[:min(12, len(headSHA))],
		SubjectHash: "git-head:" + headSHA,
		Diff:        string(diffOut),
		Blast:       blast,
	})
	if err != nil {
		return err
	}
	if strings.TrimSpace(recordOut) != "" && res.Record != nil {
		raw, err := json.MarshalIndent(res.Record, "", "  ")
		if err != nil {
			return fmt.Errorf("marshal review record: %w", err)
		}
		if err := os.WriteFile(recordOut, append(raw, '\n'), 0o600); err != nil {
			return fmt.Errorf("write review record: %w", err)
		}
	}
	return nil
}

const (
	prGatePreviewWorkers        = 4
	prGatePreviewPerFileTimeout = 30 * time.Second
	prGatePreviewMaxFileBytes   = 1 << 20 // 1 MiB, matching devmap-extract::MAX_SOURCE_BYTES
)

func runPRGatePreviews(
	ctx context.Context,
	git *proc.GitSession,
	dm *devmap.Client,
	mergeBaseSHA string,
	changedFiles []string,
	blast *devmap.Blast,
) []prgate.PreviewCheckResult {
	statusByPath := make(map[string]string)
	if blast != nil {
		for _, f := range blast.ChangedFiles {
			statusByPath[f.Path] = f.Status
		}
	}
	candidates := changedFiles
	if len(candidates) == 0 && blast != nil {
		for _, f := range blast.ChangedFiles {
			candidates = append(candidates, f.Path)
		}
	}
	seen := make(map[string]struct{}, len(candidates))
	var targets []string
	for _, p := range candidates {
		if p == "" {
			continue
		}
		if _, dup := seen[p]; dup {
			continue
		}
		seen[p] = struct{}{}
		if statusByPath[p] == "added" || statusByPath[p] == "binary" {
			continue
		}
		if !isPRGatePreviewSourcePath(p) {
			continue
		}
		targets = append(targets, p)
	}
	if len(targets) == 0 {
		return nil
	}

	perFileTimeout := prGatePreviewPerFileTimeout
	if dm.Timeout > 0 && dm.Timeout < perFileTimeout {
		perFileTimeout = dm.Timeout
	}

	results := make([]prgate.PreviewCheckResult, len(targets))
	hasResult := make([]bool, len(targets))

	jobs := make(chan int, len(targets))
	for i := range targets {
		jobs <- i
	}
	close(jobs)

	workers := prGatePreviewWorkers
	if len(targets) < workers {
		workers = len(targets)
	}

	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			workerClient := devmap.New(dm.Binary, dm.Root)
			workerClient.Timeout = perFileTimeout
			for idx := range jobs {
				p := targets[idx]
				if ctx.Err() != nil {
					results[idx] = prgate.PreviewCheckResult{Path: p, Skipped: true}
					hasResult[idx] = true
					continue
				}
				fileCtx, cancel := context.WithTimeout(ctx, perFileTimeout)
				// Check whether the file existed at mergeBaseSHA; newly added files
				// have no prior symbols to remove or break.
				existsRes, existsErr := git.Run(fileCtx, 1024, "cat-file", "-e", mergeBaseSHA+":"+p)
				if existsErr != nil || existsRes.ExitCode != 0 {
					cancel()
					if ctx.Err() != nil {
						results[idx] = prgate.PreviewCheckResult{Path: p, Skipped: true}
						hasResult[idx] = true
					}
					continue
				}
				baseRes, baseErr := git.Run(fileCtx, prGatePreviewMaxFileBytes, "show", mergeBaseSHA+":"+p)
				if baseErr != nil || baseRes.ExitCode != 0 {
					cancel()
					if ctx.Err() != nil {
						results[idx] = prgate.PreviewCheckResult{Path: p, Skipped: true}
					} else {
						if baseErr == nil {
							baseErr = fmt.Errorf("git show %s:%s exited %d", mergeBaseSHA, p, baseRes.ExitCode)
						}
						results[idx] = prgate.PreviewCheckResult{Path: p, Err: baseErr}
					}
					hasResult[idx] = true
					continue
				}
				rep, err := workerClient.Preview(fileCtx, p, baseRes.Stdout)
				cancel()
				if err != nil {
					if ctx.Err() != nil && errors.Is(err, context.DeadlineExceeded) {
						results[idx] = prgate.PreviewCheckResult{Path: p, Skipped: true}
					} else {
						results[idx] = prgate.PreviewCheckResult{Path: p, Err: err}
					}
					hasResult[idx] = true
					continue
				}
				normalizePRGatePreviewDirection(rep)
				results[idx] = prgate.PreviewCheckResult{Path: p, Report: rep}
				hasResult[idx] = true
			}
		}()
	}
	wg.Wait()

	out := make([]prgate.PreviewCheckResult, 0, len(targets))
	for i := range results {
		if hasResult[i] {
			out = append(out, results[i])
		}
	}
	return out
}

// normalizePRGatePreviewDirection converts a `devmap preview` report computed
// with headSHA on disk and mergeBaseSHA on stdin into PR direction (base -> head).
// Symbols present in mergeBaseSHA (stdin) but absent in headSHA (disk) are
// reported by devmap preview as Added; in PR direction they are Removed.
func normalizePRGatePreviewDirection(rep *devmap.PreviewReport) {
	if rep == nil {
		return
	}
	for i := range rep.Symbols {
		switch rep.Symbols[i].Change {
		case devmap.PreviewChangeAdded:
			rep.Symbols[i].Change = devmap.PreviewChangeRemoved
		case devmap.PreviewChangeRemoved:
			rep.Symbols[i].Change = devmap.PreviewChangeAdded
		}
	}
}

func isPRGatePreviewSourcePath(p string) bool {
	lower := strings.ToLower(p)
	for _, seg := range strings.Split(lower, "/") {
		if seg == "testdata" || seg == "fixtures" || seg == "__fixtures__" || seg == "vendor" || seg == "node_modules" {
			return false
		}
	}
	switch strings.ToLower(filepath.Ext(p)) {
	case ".go", ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs",
		".py", ".java", ".kt", ".c", ".cc", ".cpp", ".h", ".hpp",
		".cs", ".rb", ".php", ".swift", ".scala", ".ex", ".exs", ".zig", ".lua":
		return true
	default:
		return false
	}
}

func resolvePRGateDCRedact(root, flagPath string) (*redact.Scrubber, error) {
	if flagPath != "" {
		client, err := redact.ResolveOutside(root, flagPath)
		if err != nil {
			return nil, err
		}
		return &redact.Scrubber{Client: client, RequireBinary: true}, nil
	}
	if env := proc.EnvOverride(redact.BinaryEnv); env.Path != "" {
		client, err := redact.ResolveOutside(root, "")
		if err != nil {
			return nil, err
		}
		return &redact.Scrubber{Client: client, RequireBinary: true}, nil
	}
	client, err := redact.ResolveOutside(root, "")
	if err == nil {
		return &redact.Scrubber{Client: client, RequireBinary: true}, nil
	}
	if errors.Is(err, exec.ErrNotFound) {
		return &redact.Scrubber{}, nil
	}
	return nil, err
}

func resolvePRGateDevmap(root, flagPath string) (string, error) {
	override := proc.EnvOverride("DEVMAP_BIN")
	if flagPath != "" {
		override = proc.Override{Path: flagPath, Source: "--devmap"}
	}
	bin, err := proc.ResolveComponent("devmap", root, override)
	if err != nil {
		return "", err
	}
	if err := ensureOutsideRepo(root, bin, "devmap"); err != nil {
		return "", err
	}
	return bin, nil
}

func resolvePRGateDCVerify(root, flagPath string) (*dcverify.Client, error) {
	if flagPath != "" {
		bin, err := proc.ResolveComponent("dcverify", root, proc.Override{Path: flagPath, Source: "--dcverify"})
		if err != nil {
			return nil, err
		}
		if err := ensureOutsideRepo(root, bin, "dcverify"); err != nil {
			return nil, err
		}
		return dcverify.New(bin, root), nil
	}
	client := verify.RigorClient(root)
	if client == nil {
		return nil, errors.New("dcverify binary not found outside repository")
	}
	if err := ensureOutsideRepo(root, client.Binary, "dcverify"); err != nil {
		return nil, err
	}
	return client, nil
}

// ensureOutsideRepo refuses any executable located inside the repository under
// analysis, preventing an untrusted PR from supplying its own verifier binary.
func ensureOutsideRepo(root, bin, name string) error {
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		resolvedRoot = filepath.Clean(root)
	}
	resolvedBin, err := filepath.EvalSymlinks(bin)
	if err != nil {
		resolvedBin = filepath.Clean(bin)
	}
	rel, err := filepath.Rel(resolvedRoot, resolvedBin)
	if err != nil {
		return nil
	}
	if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
		return fmt.Errorf("refusing %s binary %q inside repository under analysis", name, bin)
	}
	return nil
}

func emitPRGateOutputs(ctx context.Context, rep prgate.Report, scrubber *redact.Scrubber, format string, emitAnnotations bool, jsonOut, markdownOut, sarifOut string, stdout, stderr io.Writer) error {
	rendered, err := prgate.RenderScrubbed(ctx, rep, scrubber)
	if err != nil {
		return fmt.Errorf("egress render/scrub: %w", err)
	}
	jsonBytes := rendered.JSON
	md := rendered.Markdown
	sarifBytes := rendered.SARIF
	anns := rendered.Annotations

	if jsonOut != "" {
		if err := writeFileAtomic(jsonOut, jsonBytes); err != nil {
			return fmt.Errorf("write --json-out: %w", err)
		}
	}
	if markdownOut != "" {
		if err := writeFileAtomic(markdownOut, []byte(md)); err != nil {
			return fmt.Errorf("write --markdown-out: %w", err)
		}
	}
	if sarifOut != "" {
		if err := writeFileAtomic(sarifOut, sarifBytes); err != nil {
			return fmt.Errorf("write --sarif-out: %w", err)
		}
	}

	switch format {
	case "json":
		if _, err := stdout.Write(jsonBytes); err != nil {
			return err
		}
	case "markdown":
		if _, err := io.WriteString(stdout, md); err != nil {
			return err
		}
	case "sarif":
		if _, err := stdout.Write(sarifBytes); err != nil {
			return err
		}
	case "annotations":
		for _, a := range anns {
			if _, err := fmt.Fprintln(stdout, a); err != nil {
				return err
			}
		}
	}

	if emitAnnotations && format != "annotations" {
		for _, a := range anns {
			if _, err := fmt.Fprintln(stderr, a); err != nil {
				return err
			}
		}
	}
	return nil
}

func writeFileAtomic(path string, data []byte) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, filepath.Base(path)+".tmp*")
	if err != nil {
		return err
	}
	_, werr := tmp.Write(data)
	cerr := tmp.Close()
	if err := errors.Join(werr, cerr); err != nil {
		_ = os.Remove(tmp.Name())
		return err
	}
	if err := os.Rename(tmp.Name(), path); err != nil {
		_ = os.Remove(tmp.Name())
		return err
	}
	return nil
}
