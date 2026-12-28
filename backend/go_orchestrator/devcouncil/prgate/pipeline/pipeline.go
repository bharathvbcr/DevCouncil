// Package pipeline implements the shared in-process `pr-gate` orchestration
// used by both the `devcouncil pr-gate` CLI and the hosted `devcouncil-app`
// GitHub App runner.
//
// Invariants:
//   - Computes `merge-base` and collects `verify.RangeState` once per run.
//   - Executes `verify.RunRange` (with `dcverify`) and DevMap `PRGateBundle`
//     (with warm-MCP fallback) in-process against bounded external subprocesses.
//   - Enforces strict outside-repository validation for all pinned external
//     binaries (`devmap`, `dcverify`, `dcredact`).
//   - Preserves fail-closed verification when `dcverify` is missing or fails.
package pipeline

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

const (
	// PreviewWorkers bounds parallel fallback `devmap preview` workers.
	PreviewWorkers = 4
	// PreviewPerFileTimeout bounds each per-file `devmap preview` invocation.
	PreviewPerFileTimeout = 30 * time.Second
	// PreviewMaxFileBytes matches devmap-extract::MAX_SOURCE_BYTES (1 MiB).
	PreviewMaxFileBytes = 1 << 20

	defaultPipelineTimeout = 5 * time.Minute
	dcverifyWaitDelay      = 2 * time.Second
)

// Options configures a single in-process PR gate pipeline execution.
type Options struct {
	Root    string
	BaseSHA string
	HeadSHA string
	Mode    string

	// Pinned external tool paths (each validated strictly outside Root).
	DevMapBin                string
	DCVerifyBin              string
	DCRedactBin              string
	AllowLocalRedactFallback bool

	BuildIndex bool
	Timeout    time.Duration

	// Git optionally supplies a pre-existing GitSession for Root. When nil,
	// Run creates a guarded session via proc.NewGitSession(opts.Root).
	Git *proc.GitSession

	// Env, when non-nil, overrides the environment passed to external child
	// subprocesses (`dcverify`, `devmap`) so hosted runners can enforce a
	// sanitized allowlist (e.g. GOTOOLCHAIN=local and stripped credentials).
	Env []string

	CoveragePath         string
	EnforceCoverage      bool
	MinCoverageRatio     float64
	AccessProvenance     bool
	StrictUnattributed   bool
	FullSuiteVerifiedSHA string
	CheckCollisions      bool

	// PrecomputedRange, when non-nil, supplies an already-validated
	// verify.RangeResult (e.g. from CLI `--precomputed-verify-json`) so Run
	// skips CollectRangeState and dcverify while still running DevMap analysis
	// and prgate.Evaluate.
	PrecomputedRange *verify.RangeResult

	// ExtraEval, when non-nil, is invoked just before prgate.Evaluate with the
	// resolved git session, mergeBaseSHA, headSHA, and rangeGitErr so CLI
	// callers can attach optional standalone inputs (such as --merge-tree and
	// --merge-queue results).
	ExtraEval func(ctx context.Context, git *proc.GitSession, mergeBaseSHA, headSHA string, rangeGitErr error, in *prgate.EvalInput)

	// OnStage, when non-nil, is told which stage is about to run: rigor (not
	// with PrecomputedRange), map, then evaluate. It is for progress display
	// only: it runs on the pipeline's goroutine, so it must return at once, and
	// a panic in it is discarded.
	OnStage func(prgate.ProgressStage)
}

func (o Options) enterStage(stage prgate.ProgressStage) {
	if o.OnStage == nil {
		return
	}
	defer func() { _ = recover() }()
	o.OnStage(stage)
}

// Result holds the single-pass verification range result and final evaluated
// PR gate report returned by Run.
type Result struct {
	MergeBaseSHA string
	HeadSHA      string
	Range        verify.RangeResult
	RangeGitErr  error
	Report       prgate.Report
	Blast        *devmap.Blast
	BuildReport  *devmap.BuildReport
}

// Run executes the full PR gate verification and DevMap blast pipeline once
// in-process and returns both the underlying verify.RangeResult and the
// evaluated prgate.Report.
func Run(ctx context.Context, opts Options) Result {
	mode := strings.TrimSpace(opts.Mode)
	if mode == "" {
		mode = "enforce"
	}

	if mode == "off" {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    "off",
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
		})
		return Result{
			HeadSHA: opts.HeadSHA,
			Report:  rep,
		}
	}

	runCtx := ctx
	var cancel context.CancelFunc
	timeout := opts.Timeout
	if timeout > 0 {
		runCtx, cancel = context.WithTimeout(ctx, timeout)
		defer cancel()
	} else {
		timeout = defaultPipelineTimeout
	}

	git := opts.Git
	if git == nil {
		var gitSessErr error
		git, gitSessErr = proc.NewGitSession(opts.Root)
		if gitSessErr != nil {
			rangeRes := verify.RunRange(runCtx, verify.RangeInput{
				Root:     opts.Root,
				BaseSHA:  opts.BaseSHA,
				HeadSHA:  opts.HeadSHA,
				GateMode: mode,
				GitErr:   gitSessErr,
			})
			rep := prgate.Evaluate(prgate.EvalInput{
				Mode:    mode,
				BaseSHA: opts.BaseSHA,
				HeadSHA: opts.HeadSHA,
				Range:   rangeRes,
			})
			return Result{
				HeadSHA:     opts.HeadSHA,
				Range:       rangeRes,
				RangeGitErr: gitSessErr,
				Report:      rep,
			}
		}
	}

	actualHead, headErr := gitrev.ResolveRevSession(runCtx, git, "HEAD")
	if headErr != nil {
		gitErr := fmt.Errorf("resolve HEAD: %w", headErr)
		rangeRes := verify.RunRange(runCtx, verify.RangeInput{
			Root:     opts.Root,
			BaseSHA:  opts.BaseSHA,
			HeadSHA:  opts.HeadSHA,
			GateMode: mode,
			GitErr:   gitErr,
		})
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:    mode,
			BaseSHA: opts.BaseSHA,
			HeadSHA: opts.HeadSHA,
			Range:   rangeRes,
		})
		return Result{
			HeadSHA:     opts.HeadSHA,
			Range:       rangeRes,
			RangeGitErr: gitErr,
			Report:      rep,
		}
	}

	headSHA := opts.HeadSHA
	if headSHA == "" {
		headSHA = actualHead
	}
	if actualHead != headSHA {
		rep := prgate.Evaluate(prgate.EvalInput{
			Mode:             mode,
			BaseSHA:          opts.BaseSHA,
			HeadSHA:          headSHA,
			CheckoutMismatch: true,
		})
		return Result{
			HeadSHA: headSHA,
			Report:  rep,
		}
	}

	mergeBaseSHA, mbErr := gitrev.MergeBaseSession(runCtx, git, opts.BaseSHA, headSHA)

	var state verify.RangeState
	var rangeGitErr error
	var rangeRes verify.RangeResult
	if opts.PrecomputedRange != nil {
		rangeRes = *opts.PrecomputedRange
		state.Changed = append([]string(nil), rangeRes.ChangedFiles...)
		if rangeRes.RigorError && (rangeRes.RigorErrorCode == verify.RangeErrGitError || rangeRes.RigorErrorCode == verify.RangeErrDirtyWorktree) {
			detail := strings.TrimSpace(rangeRes.RigorErrorDetail)
			if detail == "" {
				detail = rangeRes.RigorErrorCode
			}
			rangeGitErr = errors.New(detail)
		}
	} else {
		opts.enterStage(prgate.StageRigor)
		if mbErr != nil {
			rangeGitErr = fmt.Errorf("merge-base(%s, %s): %w", opts.BaseSHA, headSHA, mbErr)
		} else {
			state, rangeGitErr = verify.CollectRangeState(runCtx, opts.Root, mergeBaseSHA, headSHA)
		}

		// Resolve dcverify strictly outside the repository under analysis.
		rigorClient, dcverifyErr := ResolveDCVerify(opts.Root, opts.DCVerifyBin)
		if dcverifyErr != nil {
			// Pass nil client so verify.RunRange records dcverify_missing / error
			// (fail closed, no AllowNoRigor).
			rigorClient = nil
		} else {
			if opts.Timeout > 0 {
				rigorClient.Timeout = opts.Timeout
			}
			if opts.Env != nil {
				rigorClient.Runner = boundedDCVerifyRunner(opts.Env)
			}
		}

		rangeRes = verify.RunRange(runCtx, verify.RangeInput{
			Root:             opts.Root,
			BaseSHA:          mergeBaseSHA,
			HeadSHA:          headSHA,
			GateMode:         mode,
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
	}

	opts.enterStage(prgate.StageMap)

	// Run DevMap build (if requested) + blast + breaking-check + diff-check +
	// diagnostics + preview + shape-check on mergeBase..headSHA.
	var (
		blast         *devmap.Blast
		blastErr      error
		buildReport   *devmap.BuildReport
		diffCheck     *devmap.DiffCheck
		diffCheckErr  error
		previews      []prgate.PreviewCheckResult
		previewsErr   error
		shapeCheck    *devmap.ShapeCheckReport
		shapeCheckErr error
		breaking      *devmap.BreakingCheckReport
		breakingErr   error
		diag          *devmap.Diagnostics
		diagErr       error
		accessSummary *prgate.AccessProvenanceSummary
	)

	if rangeGitErr != nil {
		blastErr = rangeGitErr
		diffCheckErr = rangeGitErr
		diagErr = rangeGitErr
	} else if runCtx.Err() != nil {
		blastErr = runCtx.Err()
		diffCheckErr = runCtx.Err()
		diagErr = runCtx.Err()
	} else {
		dmBin, dmErr := ResolveDevmap(opts.Root, opts.DevMapBin)
		if dmErr != nil {
			blastErr = dmErr
			diffCheckErr = dmErr
			diagErr = dmErr
		} else {
			dm := devmap.New(dmBin, opts.Root)
			dm.Timeout = timeout
			if opts.Env != nil {
				dm.Env = append([]string(nil), opts.Env...)
			}
			defer dm.Close()

			if opts.BuildIndex {
				var buildErr error
				buildReport, buildErr = dm.Build(runCtx, timeout)
				if buildErr != nil {
					blastErr = fmt.Errorf("devmap build: %w", buildErr)
					diffCheckErr = blastErr
					diagErr = blastErr
				}
			}
			if blastErr == nil {
				accessTimeout := prgate.DefaultAccessTimeout
				if timeout > 0 && timeout < accessTimeout {
					accessTimeout = timeout
				}
				perFileTimeout := PreviewPerFileTimeout
				if timeout > 0 && timeout < perFileTimeout {
					perFileTimeout = timeout
				}

				bundle, bundleErr := dm.PRGateBundle(runCtx, devmap.PRGateBundleOptions{
					Since:               mergeBaseSHA,
					Head:                headSHA,
					DiagnosticPaths:     state.Changed,
					ChangedFiles:        rangeRes.ChangedFiles,
					AccessProvenance:    opts.AccessProvenance,
					AccessMaxSeeds:      prgate.DefaultAccessMaxSeeds,
					AccessTimeout:       accessTimeout,
					PreviewTimeout:      perFileTimeout,
					PreviewMaxFileBytes: PreviewMaxFileBytes,
				})
				switch {
				case bundleErr == nil:
					blast, blastErr = bundle.Blast, bundle.BlastErr
					diffCheck, diffCheckErr = bundle.DiffCheck, bundle.DiffCheckErr
					breaking, breakingErr = bundle.BreakingCheck, bundle.BreakingCheckErr
					diag, diagErr = bundle.Diagnostics, bundle.DiagnosticsErr
					shapeCheck, shapeCheckErr = bundle.ShapeCheck, bundle.ShapeCheckErr
					previewsErr = bundle.PreviewsErr
					if len(bundle.Previews) > 0 {
						previews = make([]prgate.PreviewCheckResult, len(bundle.Previews))
						for i, item := range bundle.Previews {
							rep := item.Report
							if rep != nil {
								NormalizePreviewDirection(rep)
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
					dm.EnableWarmMCPContext(runCtx)
					blast, blastErr = dm.Blast(runCtx, mergeBaseSHA)
					diffCheck, diffCheckErr = dm.DiffCheck(runCtx, mergeBaseSHA)
					breaking, breakingErr = dm.BreakingCheck(runCtx, mergeBaseSHA, headSHA)
					diag, diagErr = dm.Diagnostics(runCtx, devmap.DiagnosticsOptions{
						Paths: state.Changed,
					})
					if blastErr == nil {
						previews = RunPreviews(runCtx, git, dm, mergeBaseSHA, rangeRes.ChangedFiles, blast)
						shapeCheck, shapeCheckErr = dm.ShapeCheck(runCtx, "")
					}
					if blastErr == nil && blast != nil && opts.AccessProvenance {
						accessSummary = prgate.CollectAccessProvenance(runCtx, dm, blast.Seeds, prgate.AccessProvenanceOptions{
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

	opts.enterStage(prgate.StageEvaluate)

	var collisions *prgate.CollisionCheckResult
	if opts.CheckCollisions {
		// Called even after the deadline: the check then answers incomplete,
		// where a nil result would read as not configured.
		res := prgate.CheckRemoteClaimCollisions(runCtx, git, blast, headSHA, opts.BaseSHA)
		collisions = &res
	}

	repoMap, _ := repomap.LoadForRoot(opts.Root)

	evalIn := prgate.EvalInput{
		Mode:                 mode,
		BaseSHA:              opts.BaseSHA,
		HeadSHA:              headSHA,
		MergeBaseSHA:         mergeBaseSHA,
		Range:                rangeRes,
		Blast:                blast,
		BlastErr:             blastErr,
		DiffCheck:            diffCheck,
		DiffCheckErr:         diffCheckErr,
		Previews:             previews,
		PreviewsErr:          previewsErr,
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
	}
	if opts.ExtraEval != nil {
		opts.ExtraEval(runCtx, git, mergeBaseSHA, headSHA, rangeGitErr, &evalIn)
	}
	rep := prgate.Evaluate(evalIn)

	return Result{
		MergeBaseSHA: mergeBaseSHA,
		HeadSHA:      headSHA,
		Range:        rangeRes,
		RangeGitErr:  rangeGitErr,
		Report:       rep,
		Blast:        blast,
		BuildReport:  buildReport,
	}
}

// boundedDCVerifyRunner builds a dcverify.Runner that enforces process-group
// isolation, bounded stdout/stderr capture, and an explicit sanitized
// environment slice.
func boundedDCVerifyRunner(env []string) dcverify.Runner {
	envCopy := append([]string(nil), env...)
	return func(ctx context.Context, req dcverify.ExecRequest) dcverify.ExecResult {
		runCtx, cancel := context.WithTimeout(ctx, req.Timeout)
		defer cancel()

		cmd := exec.CommandContext(runCtx, req.Binary, req.Args...)
		proc.ConfigureGroup(cmd)
		cmd.Env = append([]string(nil), envCopy...)
		cmd.Stdin = strings.NewReader(req.Stdin)
		stdout := &proc.CappedBuffer{Limit: req.StdoutLimit}
		stderr := &proc.CappedBuffer{Limit: req.StderrLimit}
		cmd.Stdout = stdout
		cmd.Stderr = stderr
		cmd.WaitDelay = dcverifyWaitDelay

		runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
		if timedOut {
			return dcverify.ExecResult{TimedOut: true}
		}
		return dcverify.ExecResult{
			Stdout:           stdout.Bytes(),
			Stderr:           stderr.Bytes(),
			StdoutOverflowed: stdout.Overflowed(),
			Err:              runErr,
		}
	}
}

// RunPreviews runs `devmap preview` concurrently across changed source files
// against mergeBaseSHA. Used when `devmap prgate-bundle` is unsupported.
func RunPreviews(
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
		if !isPreviewSourcePath(p) {
			continue
		}
		targets = append(targets, p)
	}
	if len(targets) == 0 {
		return nil
	}

	perFileTimeout := PreviewPerFileTimeout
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

	workers := PreviewWorkers
	if len(targets) < workers {
		workers = len(targets)
	}

	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			workerClient := dm.WarmSession()
			defer workerClient.Close()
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
				absent, absentErr := absentAt(fileCtx, git, mergeBaseSHA, p)
				if absent || absentErr != nil {
					if fileCtx.Err() != nil {
						results[idx] = prgate.PreviewCheckResult{Path: p, Skipped: true}
					} else {
						results[idx] = prgate.PreviewCheckResult{Path: p, Err: absentErr}
					}
					cancel()
					hasResult[idx] = !absent
					continue
				}
				baseRes, baseErr := git.Run(fileCtx, PreviewMaxFileBytes, "show", mergeBaseSHA+":"+p)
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
				NormalizePreviewDirection(rep)
				results[idx] = prgate.PreviewCheckResult{Path: p, Report: rep}
				if baseRes.Truncated {
					// What was declared past the cut was not compared, so the
					// report counts and is still not the whole answer.
					results[idx].Err = fmt.Errorf("%s at %s exceeds %d bytes", p, mergeBaseSHA, PreviewMaxFileBytes)
				}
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

// absentAt reports whether git says that rev has no file p, or a submodule
// there. `ls-tree` lists nothing for an absent path and fails for an unreadable
// one; `cat-file` fails for both.
func absentAt(ctx context.Context, git *proc.GitSession, rev, p string) (bool, error) {
	res, err := git.Run(ctx, 64<<10, "--literal-pathspecs", "ls-tree", "--full-tree", "-z", rev, "--", p)
	return err == nil && (len(res.Stdout) == 0 || strings.HasPrefix(string(res.Stdout), "160000 ")), err
}

// NormalizePreviewDirection converts a `devmap preview` report computed with
// headSHA on disk and mergeBaseSHA on stdin into PR direction (base -> head).
// Symbols present in mergeBaseSHA (stdin) but absent in headSHA (disk) are
// reported by devmap preview as Added; in PR direction they are Removed.
func NormalizePreviewDirection(rep *devmap.PreviewReport) {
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

func isPreviewSourcePath(p string) bool {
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

// ResolveDCRedact resolves the fail-closed dcredact egress scrubber outside root.
func ResolveDCRedact(root, flagPath string, allowLocalFallback bool) (*redact.Scrubber, error) {
	return redact.ResolveStrict(redact.StrictOptions{
		Root:               root,
		ExplicitPath:       flagPath,
		AllowLocalFallback: allowLocalFallback,
	})
}

// ResolveDevmap resolves the devmap binary strictly outside root.
func ResolveDevmap(root, flagPath string) (string, error) {
	override := proc.EnvOverride("DEVMAP_BIN")
	if flagPath != "" {
		override = proc.Override{Path: flagPath, Source: "--devmap"}
	}
	bin, err := proc.ResolveComponent("devmap", root, override)
	if err != nil {
		return "", err
	}
	if err := EnsureOutsideRepo(root, bin, "devmap"); err != nil {
		return "", err
	}
	return bin, nil
}

// ResolveDCVerify resolves the dcverify binary strictly outside root.
func ResolveDCVerify(root, flagPath string) (*dcverify.Client, error) {
	if flagPath != "" {
		bin, err := proc.ResolveComponent("dcverify", root, proc.Override{Path: flagPath, Source: "--dcverify"})
		if err != nil {
			return nil, err
		}
		if err := EnsureOutsideRepo(root, bin, "dcverify"); err != nil {
			return nil, err
		}
		return dcverify.New(bin, root), nil
	}
	client := verify.RigorClient(root)
	if client == nil {
		return nil, errors.New("dcverify binary not found outside repository")
	}
	if err := EnsureOutsideRepo(root, client.Binary, "dcverify"); err != nil {
		return nil, err
	}
	return client, nil
}

// EnsureOutsideRepo refuses any executable located inside the repository under
// analysis, preventing an untrusted PR from supplying its own verifier binary.
func EnsureOutsideRepo(root, bin, name string) error {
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
