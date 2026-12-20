package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"math"
	"os"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func runPRGate(args []string) int {
	if len(args) > 0 {
		switch args[0] {
		case "action":
			return runPRGateAction(args[1:])
		case "resolve-pr":
			return runPRGateResolvePR(args[1:])
		case "post":
			return runPRGatePost(args[1:])
		}
	}

	fs := flag.NewFlagSet("pr-gate", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)
	fs.Usage = func() {
		console.Errorf(`Usage:
  devcouncil pr-gate --base SHA [--head SHA] [--repo DIR | --project-root DIR]
                     [--mode enforce|advisory|off]
                     [--devmap BIN] [--dcverify BIN] [--dcredact BIN]
                     [--precomputed-verify-json PATH]
                     [--format json|markdown|sarif|annotations]
                     [--json-out PATH] [--markdown-out PATH] [--sarif-out PATH]
                     [--annotations] [--build-index=true|false]
                     [--access-provenance=true|false]
                     [--strict-unattributed] [--full-suite-verified SHA]
                     [--check-collisions=true|false]
                     [--merge-tree] [--merge-queue] [--sibling REF]...
                     [--coverage PATH] [--enforce-coverage] [--min-coverage-ratio RATIO]
                     [--timeout 5m]
  devcouncil pr-gate action [flags]
  devcouncil pr-gate resolve-pr [flags]
  devcouncil pr-gate post [flags]

Exit codes:
  0   passed (or mode=off skipped)
  1   blocked (blocking findings)
  2   error or degraded (could not verify completely; never neutral)
  64  usage error
`)
	}

	var (
		baseFlag                 string
		headFlag                 string
		repoFlag                 string
		projectRootFlag          string
		modeFlag                 string
		devmapFlag               string
		dcverifyFlag             string
		dcredactFlag             string
		precomputedVerifyJSON    string
		allowLocalRedactFallback bool
		formatFlag               string
		jsonOut                  string
		markdownOut              string
		sarifOut                 string
		emitAnnotations          bool
		buildIndex               bool
		accessProvenance         bool
		strictUnattributed       bool
		fullSuiteVerifiedFlag    string
		checkCollisions          bool
		mergeTree                bool
		mergeQueue               bool
		siblingFlags             stringSliceFlag
		coveragePath             string
		enforceCoverage          bool
		minCoverageRatio         float64
		timeout                  time.Duration
	)
	fs.StringVar(&baseFlag, "base", "", "base commit SHA (40-hex)")
	fs.StringVar(&headFlag, "head", "", "head commit SHA (40-hex; defaults to checked-out HEAD)")
	fs.StringVar(&repoFlag, "repo", "", "repository root directory")
	fs.StringVar(&projectRootFlag, "project-root", "", "alias for --repo")
	fs.StringVar(&modeFlag, "mode", "enforce", "gate mode: enforce, advisory, or off (never read from PR tree)")
	fs.StringVar(&devmapFlag, "devmap", "", "devmap binary path (must be outside repository)")
	fs.StringVar(&dcverifyFlag, "dcverify", "", "dcverify binary path (must be outside repository)")
	fs.StringVar(&dcredactFlag, "dcredact", "", "dcredact binary path for fail-closed egress scrubbing (must be outside repository)")
	fs.StringVar(&precomputedVerifyJSON, "precomputed-verify-json", "", "precomputed Stage 2 verify handoff JSON path (must be outside repository)")
	fs.BoolVar(&allowLocalRedactFallback, "allow-local-redact-fallback", false, "explicit local-only override allowing pure-Go fallback scrubber when dcredact is absent")
	fs.StringVar(&formatFlag, "format", "json", "stdout format: json, markdown, sarif, or annotations")
	fs.StringVar(&jsonOut, "json-out", "", "write devcouncil.pr_gate/v1 JSON report to PATH")
	fs.StringVar(&markdownOut, "markdown-out", "", "write privacy-safe Markdown summary to PATH")
	fs.StringVar(&sarifOut, "sarif-out", "", "write SARIF 2.1.0 report to PATH")
	fs.BoolVar(&emitAnnotations, "annotations", false, "also print GitHub workflow annotations")
	fs.BoolVar(&buildIndex, "build-index", true, "run devmap build before blast")
	fs.BoolVar(&accessProvenance, "access-provenance", true, "run advisory DevMap access-provenance adapter for blast seeds")
	fs.BoolVar(&strictUnattributed, "strict-unattributed", false, "promote outside_every_symbol blast notices to degraded checks")
	fs.BoolVar(&checkCollisions, "check-collisions", true, "check current PR devmap blast Seeds against refs/notes/waylode-claims on active remote branches")
	fs.BoolVar(&mergeTree, "merge-tree", false, "run hardened 3-way git merge-tree conflict checks against each --sibling ref")
	fs.BoolVar(&mergeQueue, "merge-queue", false, "run devmap merge-queue-plan across --head and --sibling refs, incorporating --merge-tree conflicts")
	fs.Var(&siblingFlags, "sibling", "sibling commit SHA or git ref for --merge-tree and --merge-queue (repeatable)")
	fs.StringVar(&fullSuiteVerifiedFlag, "full-suite-verified", "", "trusted CI 40-hex commit SHA verified by full test suite fallback (must match head SHA; never read from PR tree)")
	fs.StringVar(&coveragePath, "coverage", "", "optional coverage profile path")
	fs.BoolVar(&enforceCoverage, "enforce-coverage", false, "require diff coverage measurement and block on uncovered added lines (never read from PR tree)")
	fs.Float64Var(&minCoverageRatio, "min-coverage-ratio", 0.0, "minimum added-line coverage ratio in [0.0, 1.0] when --enforce-coverage is set")
	fs.DurationVar(&timeout, "timeout", 5*time.Minute, "timeout for devmap build and blast")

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

	format := strings.ToLower(strings.TrimSpace(formatFlag))
	switch format {
	case "json", "markdown", "sarif", "annotations":
	default:
		console.Errorf("pr-gate: invalid --format %q (expected json, markdown, sarif, or annotations)\n", formatFlag)
		return prgate.ExitUsage
	}
	if math.IsNaN(minCoverageRatio) || math.IsInf(minCoverageRatio, 0) || minCoverageRatio < 0.0 || minCoverageRatio > 1.0 {
		console.Errorf("pr-gate: --min-coverage-ratio must be in [0.0, 1.0] (got %v)\n", minCoverageRatio)
		return prgate.ExitUsage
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
	if mode != "off" {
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
		if fullSuiteVerifiedFlag != "" && !gitrev.IsSHA40(fullSuiteVerifiedFlag) {
			console.Errorf("pr-gate: --full-suite-verified must be a 40-character lowercase hex commit SHA (got %q)\n", fullSuiteVerifiedFlag)
			return prgate.ExitUsage
		}
		for _, sib := range siblingFlags {
			if !gitrev.IsRefToken(sib) {
				console.Errorf("pr-gate: invalid --sibling ref %q\n", sib)
				return prgate.ExitUsage
			}
		}
	}

	_, exitCode := evaluateAndEmitPRGate(ctx, prGateEvalOptions{
		Root:                     root,
		BaseSHA:                  baseFlag,
		HeadSHA:                  headFlag,
		Mode:                     mode,
		DevmapFlag:               devmapFlag,
		DCVerifyFlag:             dcverifyFlag,
		DCRedactFlag:             dcredactFlag,
		PrecomputedVerifyJSON:    precomputedVerifyJSON,
		AllowLocalRedactFallback: allowLocalRedactFallback,
		Format:                   format,
		JSONOut:                  jsonOut,
		MarkdownOut:              markdownOut,
		SARIFOut:                 sarifOut,
		EmitAnnotations:          emitAnnotations,
		BuildIndex:               buildIndex,
		CoveragePath:             coveragePath,
		Timeout:                  timeout,
		AccessProvenance:         accessProvenance,
		StrictUnattributed:       strictUnattributed,
		FullSuiteVerifiedSHA:     fullSuiteVerifiedFlag,
		CheckCollisions:          checkCollisions,
		MergeTree:                mergeTree,
		MergeQueue:               mergeQueue,
		Siblings:                 []string(siblingFlags),
		EnforceCoverage:          enforceCoverage,
		MinCoverageRatio:         minCoverageRatio,
	})
	return exitCode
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

func resolvePRGateDCRedact(root, flagPath string, allowLocalFallback bool) (*redact.Scrubber, error) {
	return redact.ResolveStrict(redact.StrictOptions{
		Root:               root,
		ExplicitPath:       flagPath,
		AllowLocalFallback: allowLocalFallback,
	})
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
