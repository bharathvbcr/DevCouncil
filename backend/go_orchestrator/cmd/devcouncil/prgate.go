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
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/pipeline"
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
                     [--sarif-input PATH]...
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
		sarifInputs              stringSliceFlag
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
	fs.Func("sarif-input", "ingest results from an external SARIF 2.1.0 report at PATH (repeatable; must be outside repository)", func(val string) error {
		// An unset variable in a workflow must not silently drop the scan.
		if strings.TrimSpace(val) == "" {
			return errors.New("path is empty")
		}
		return sarifInputs.Set(val)
	})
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

	var repoSet, projectRootSet bool
	fs.Visit(func(f *flag.Flag) {
		switch f.Name {
		case "repo":
			repoSet = true
		case "project-root":
			projectRootSet = true
		}
	})
	if repoSet && projectRootSet && repoFlag != projectRootFlag {
		console.Errorf("pr-gate: conflicting --repo and --project-root\n")
		return prgate.ExitUsage
	}
	var root string
	switch {
	case repoSet:
		root, err = checkProjectRoot(repoFlag, "--repo")
	case projectRootSet:
		root, err = checkProjectRoot(projectRootFlag, "--project-root")
	default:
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
		// A report committed by the pull request could stand in for a scan that
		// never ran.
		for _, p := range sarifInputs {
			if err := ensurePathStrictlyOutsideRepo("--sarif-input", root, p); err != nil {
				console.Errorf("pr-gate: %v\n", err)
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
		SARIFInputs:              []string(sarifInputs),
		EnforceCoverage:          enforceCoverage,
		MinCoverageRatio:         minCoverageRatio,
	})
	return exitCode
}

func runPRGatePreviews(
	ctx context.Context,
	git *proc.GitSession,
	dm *devmap.Client,
	mergeBaseSHA string,
	changedFiles []string,
	blast *devmap.Blast,
) []prgate.PreviewCheckResult {
	return pipeline.RunPreviews(ctx, git, dm, mergeBaseSHA, changedFiles, blast)
}

func normalizePRGatePreviewDirection(rep *devmap.PreviewReport) {
	pipeline.NormalizePreviewDirection(rep)
}

func resolvePRGateDCRedact(root, flagPath string, allowLocalFallback bool) (*redact.Scrubber, error) {
	return pipeline.ResolveDCRedact(root, flagPath, allowLocalFallback)
}

func resolvePRGateDevmap(root, flagPath string) (string, error) {
	return pipeline.ResolveDevmap(root, flagPath)
}

func resolvePRGateDCVerify(root, flagPath string) (*dcverify.Client, error) {
	return pipeline.ResolveDCVerify(root, flagPath)
}

func ensureOutsideRepo(root, bin, name string) error {
	return pipeline.EnsureOutsideRepo(root, bin, name)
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
