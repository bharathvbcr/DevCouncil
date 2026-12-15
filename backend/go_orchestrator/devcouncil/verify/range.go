package verify

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// RangeState is what one collection of a commit range (`baseSHA..headSHA`)
// found. Unlike CollectGitStateReport (which inspects a local working tree and
// excludes tool-state directories from task scope), CollectRangeState inspects
// an immutable git commit range for pull-request verification:
//
//   - Every read goes through a guarded proc.GitSession (fsmonitor, hooksPath,
//     replace refs, ext-diff, textconv, color, and filter drivers neutralized).
//   - Sensitive configuration/workflow paths (`.gitattributes`,
//     `.github/workflows/*`, `action.yml`, `.devcouncil/*`, `.devmap/*`) are
//     always kept in Changed, scanned for secrets, and flagged in SensitiveFiles.
//   - Text paths whose diff git suppressed as binary (e.g. `.gitattributes -diff`
//     or `binary`) are recorded in BinarySuppressed (degrading the run) AND
//     re-diffed with `--text` so hidden secrets/stubs are still scanned.
//   - A diff exceeding gitDiffLimit sets DiffTooLarge, runs a second budgeted
//     git diff over prioritized paths (SensitiveFiles, BinarySuppressed, then
//     non-generated source files), and records omitted paths in UnscannedPaths.
type RangeState struct {
	BaseSHA string
	HeadSHA string

	Changed []string
	Added   map[string]struct{}
	Deleted map[string]struct{}

	Diff           string
	StreamDiff     bool
	Empty          bool
	DiffTooLarge   bool
	UnscannedPaths []string

	MovedGitlinks    []proc.GitlinkChange
	BinarySuppressed []string
	BinaryPaths      []string
	SensitiveFiles   []string
	DependencyFiles  []string
}

// RangeDegradedCode identifies why a range verification run was degraded.
// Fixed vocabulary so downstream renderers (PR comments, SARIF, annotations)
// never leak raw stderr or PR source text.
const (
	DegradedDiffTooLarge            = "diff_too_large"
	DegradedGitlinkMoved            = "gitlink_moved"
	DegradedBinaryDiffSuppressed    = "binary_diff_suppressed"
	DegradedSensitivePathChanged    = "sensitive_path_changed"
	DegradedStubASTFallback         = "stub_ast_degraded"
	DegradedBinarySecretScanSkipped = "binary_secret_scan_skipped"
	DegradedDevMapConeIncomplete    = "devmap_cone_incomplete"
)

// RangeDegraded is one structured degradation observed during range verification.
type RangeDegraded struct {
	Code   string `json:"code"`
	Path   string `json:"path,omitempty"`
	Detail string `json:"detail,omitempty"`
}

// RangeErrorCode identifies a fail-closed error in RunRange.
const (
	RangeErrInvalidMode         = "invalid_mode"
	RangeErrGitError            = "git_error"
	RangeErrDirtyWorktree       = "dirty_worktree"
	RangeErrDCVerifyMissing     = "dcverify_missing"
	RangeErrDCVerifyFailed      = "dcverify_failed"
	RangeErrRequiredGatesAbsent = "required_gates_missing"
	RangeErrEmptyDiffWithPaths  = "empty_diff_with_changes"
)

// ErrDirtyTrackedWorktree is returned by CollectRangeState when tracked files
// in the working tree have uncommitted modifications. dcverify reads binary
// post-images from disk, so a dirty tracked worktree cannot be verified safely
// against an immutable commit range.
var ErrDirtyTrackedWorktree = errors.New("tracked working tree has uncommitted changes")

// RangeInput is everything RunRange needs. GateMode is explicit and NEVER read
// from the untrusted PR tree's `.devcouncil/config.yaml`. AllowNoRigor does not
// exist here: PR gate fails closed when dcverify is missing or fails.
type RangeInput struct {
	Root         string
	BaseSHA      string
	HeadSHA      string
	GateMode     string
	State        RangeState
	GitErr       error
	Rigor        *dcverify.Client
	CoveragePath string
	DevMap       *devmap.Client
	PlannedFiles []dc.PlannedFile
	DevMapCone   *DevMapConeEvidence
}

// RangeResult is the deterministic outcome of verifying a commit range.
type RangeResult struct {
	Status   string
	Passed   bool
	GateMode string
	BaseSHA  string
	HeadSHA  string

	DiffEmpty        bool
	ChangedFiles     []string
	UnscannedPaths   []string
	SensitiveFiles   []string
	DependencyFiles  []string
	BinarySuppressed []string
	BinaryPaths      []string
	MovedGitlinks    []proc.GitlinkChange

	Gaps             []Gap
	BlockingGapCount int
	HardSafetyCount  int
	StubAllowedCount int
	StubAllowed      []Gap

	RigorApplied         []string
	RigorError           bool
	RigorErrorCode       string
	RigorErrorDetail     string
	StubASTNotApplicable bool

	CoverageMeasured      bool
	CoverageSkippedReason string

	Degraded        []RangeDegraded
	DegradedReasons []string
}

// IsSensitivePRPath reports whether path controls gate policy, git diff
// attributes, submodule definitions, CI execution, or DevMap/DevCouncil
// configuration. Changes to any sensitive path are always listed and raise the
// PR gate to at least degraded.
func IsSensitivePRPath(path string) bool {
	norm := strings.ToLower(strings.ReplaceAll(path, "\\", "/"))
	norm = strings.TrimPrefix(norm, "./")
	if norm == "" {
		return false
	}
	if policy.IsToolState(norm) {
		return true
	}
	if strings.HasPrefix(norm, ".github/workflows/") || strings.HasPrefix(norm, ".github/actions/") {
		return true
	}
	base := norm
	if i := strings.LastIndexByte(norm, '/'); i >= 0 {
		base = norm[i+1:]
	}
	switch base {
	case ".gitattributes", ".gitmodules", ".devmapignore", ".devcouncilignore", "action.yml", "action.yaml":
		return true
	}
	return false
}

// IsDependencyManifestPath reports whether path is a dependency manifest or
// lockfile (matching depFileNames in checks.go).
func IsDependencyManifestPath(path string) bool {
	norm := strings.ReplaceAll(path, "\\", "/")
	base := norm
	if i := strings.LastIndexByte(norm, '/'); i >= 0 {
		base = norm[i+1:]
	}
	_, ok := depFileNames[base]
	return ok
}

// isGeneratedOrLockfilePRPath reports whether path is a lockfile, snapshot,
// generated asset, or vendored/fixture file that should be deprioritized
// behind sensitive and application source files when a PR diff exceeds
// gitDiffLimit.
func isGeneratedOrLockfilePRPath(path string) bool {
	norm := strings.ToLower(strings.ReplaceAll(path, "\\", "/"))
	norm = strings.TrimPrefix(norm, "./")
	base := norm
	if i := strings.LastIndexByte(norm, '/'); i >= 0 {
		base = norm[i+1:]
	}
	switch base {
	case "cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock",
		"bun.lock", "bun.lockb", "poetry.lock", "pipfile.lock",
		"gemfile.lock", "composer.lock", "go.sum", "flake.lock",
		"podfile.lock", "package.resolved", "uv.lock", "mix.lock", "pubspec.lock":
		return true
	}
	if strings.HasSuffix(base, ".snap") || strings.HasSuffix(base, ".snapshot") ||
		strings.HasPrefix(norm, "__snapshots__/") || strings.Contains(norm, "/__snapshots__/") {
		return true
	}
	if strings.HasSuffix(base, ".min.js") || strings.HasSuffix(base, ".min.css") ||
		strings.HasSuffix(base, ".map") || strings.HasSuffix(base, ".pb.go") ||
		strings.HasSuffix(base, "_pb2.py") || strings.HasSuffix(base, ".g.dart") ||
		strings.Contains(base, ".generated.") || strings.Contains(base, ".gen.") {
		return true
	}
	for _, dir := range []string{"vendor/", "vendored/", "node_modules/", "dist/", "fixtures/", "__fixtures__/", "testdata/"} {
		if strings.HasPrefix(norm, dir) || strings.Contains(norm, "/"+dir) {
			return true
		}
	}
	return false
}

// CollectRangeState collects changed files, gitlinks, binary-suppression
// signals, and sensitive/dependency paths for baseSHA..headSHA, deferring
// unified diff streaming to RunRange (`dcverify check-stream`).
func CollectRangeState(ctx context.Context, root, baseSHA, headSHA string) (RangeState, error) {
	ctx, cancel := proc.WithWalkBudget(ctx)
	defer cancel()
	_, state, err := collectRangeMetadata(ctx, root, baseSHA, headSHA)
	if err != nil {
		return RangeState{}, err
	}
	if !state.Empty {
		// Defer unified diff generation to RunRange, which pipes guarded
		// proc.GitSession `git diff` stdout directly into `dcverify check-stream`
		// without buffering the full diff in Go memory up to gitDiffLimit.
		state.StreamDiff = true
	}
	return state, nil
}

func collectRangeStateWithLimit(ctx context.Context, root, baseSHA, headSHA string, diffLimit int) (RangeState, error) {
	ctx, cancel := proc.WithWalkBudget(ctx)
	defer cancel()
	git, state, err := collectRangeMetadata(ctx, root, baseSHA, headSHA)
	if err != nil {
		return RangeState{}, err
	}
	if state.Empty {
		return state, nil
	}

	primaryArgs := []string{"-c", "core.quotePath=false", "diff", "--no-renames", baseSHA, headSHA}
	if len(state.BinarySuppressed) > 0 {
		primaryArgs = append(primaryArgs, "--", ".")
		for _, p := range state.BinarySuppressed {
			primaryArgs = append(primaryArgs, ":(top,exclude,literal)"+p)
		}
	}
	diffBytes, err := runGit(ctx, git, diffLimit, primaryArgs...)
	if errors.Is(err, ErrGitOutputTruncated) {
		if err := collectBudgetedRangeDiff(ctx, git, baseSHA, headSHA, &state, diffLimit); err != nil {
			return RangeState{}, err
		}
		return state, nil
	}
	if err != nil {
		return RangeState{}, err
	}

	var combined strings.Builder
	combined.Write(diffBytes)
	if len(state.BinarySuppressed) > 0 {
		remaining := diffLimit - combined.Len()
		if remaining <= 0 {
			if err := collectBudgetedRangeDiff(ctx, git, baseSHA, headSHA, &state, diffLimit); err != nil {
				return RangeState{}, err
			}
			return state, nil
		}
		textArgs := append([]string{"-c", "core.quotePath=false", "diff", "--text", "--no-renames", baseSHA, headSHA}, literalSpec(state.BinarySuppressed, false)...)
		textBytes, err := runGit(ctx, git, remaining, textArgs...)
		if errors.Is(err, ErrGitOutputTruncated) {
			if err := collectBudgetedRangeDiff(ctx, git, baseSHA, headSHA, &state, diffLimit); err != nil {
				return RangeState{}, err
			}
			return state, nil
		}
		if err != nil {
			return RangeState{}, err
		}
		if combined.Len() > 0 && len(textBytes) > 0 && !strings.HasSuffix(combined.String(), "\n") {
			combined.WriteByte('\n')
		}
		combined.Write(textBytes)
		if combined.Len() > diffLimit {
			if err := collectBudgetedRangeDiff(ctx, git, baseSHA, headSHA, &state, diffLimit); err != nil {
				return RangeState{}, err
			}
			return state, nil
		}
	}
	state.Diff = combined.String()
	state.Empty = len(state.Changed) == 0 && strings.TrimSpace(state.Diff) == ""
	return state, nil
}

func collectRangeMetadata(ctx context.Context, root, baseSHA, headSHA string) (*proc.GitSession, RangeState, error) {
	if !gitrev.IsFullSHA(baseSHA) {
		return nil, RangeState{}, fmt.Errorf("base revision %q is not a full commit SHA", baseSHA)
	}
	if !gitrev.IsFullSHA(headSHA) {
		return nil, RangeState{}, fmt.Errorf("head revision %q is not a full commit SHA", headSHA)
	}
	git, err := proc.NewGitSession(root)
	if err != nil {
		return nil, RangeState{}, err
	}

	// Require a clean tracked working tree before collecting range state:
	// dcverify reads post-image bytes for binary diff sections from the working
	// tree, and devmap indexes the working tree. Untracked files (such as
	// devmap's local index) are excluded via --untracked-files=no.
	statusOut, err := runGit(ctx, git, gitListingLimit, "status", "--porcelain", "--untracked-files=no")
	if err != nil {
		return nil, RangeState{}, err
	}
	if len(bytes.TrimSpace(statusOut)) > 0 {
		return nil, RangeState{}, ErrDirtyTrackedWorktree
	}

	state := RangeState{
		BaseSHA: baseSHA,
		HeadSHA: headSHA,
		Added:   map[string]struct{}{},
		Deleted: map[string]struct{}{},
	}

	nameOut, err := runGit(ctx, git, gitListingLimit, "diff", "--name-status", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return nil, RangeState{}, err
	}
	entries, err := parseNameStatus(nameOut)
	if err != nil {
		return nil, RangeState{}, err
	}
	seen := make(map[string]struct{}, len(entries))
	for _, e := range entries {
		if e.path == "" {
			continue
		}
		if _, dup := seen[e.path]; !dup {
			seen[e.path] = struct{}{}
			state.Changed = append(state.Changed, e.path)
		}
		if e.added {
			state.Added[e.path] = struct{}{}
		}
		if e.deleted {
			state.Deleted[e.path] = struct{}{}
		}
	}
	sort.Strings(state.Changed)

	for _, p := range state.Changed {
		if IsSensitivePRPath(p) {
			state.SensitiveFiles = append(state.SensitiveFiles, p)
		} else if IsDependencyManifestPath(p) {
			state.DependencyFiles = append(state.DependencyFiles, p)
		}
	}

	moved, err := rangeMovedGitlinks(ctx, git, baseSHA, headSHA)
	if err != nil {
		return nil, RangeState{}, err
	}
	state.MovedGitlinks = moved
	gitlinkSet := make(map[string]struct{}, len(moved))
	for _, g := range moved {
		gitlinkSet[g.Path] = struct{}{}
	}

	if len(state.Changed) == 0 {
		state.Empty = true
		return git, state, nil
	}

	// Detect binary sections from --numstat (`-\t-\t<path>`). Any non-deleted,
	// non-gitlink path whose blob at headSHA contains no NUL byte in its first
	// binaryProbeBytes was suppressed by `.gitattributes` (`-diff`/`binary`).
	numstatOut, err := runGit(ctx, git, gitListingLimit, "diff", "--numstat", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return nil, RangeState{}, err
	}
	for _, record := range bytes.Split(numstatOut, []byte{0}) {
		if len(record) == 0 {
			continue
		}
		parts := strings.SplitN(string(record), "\t", 3)
		if len(parts) != 3 || parts[2] == "" {
			return nil, RangeState{}, errors.New("git diff --numstat returned an unreadable record")
		}
		if parts[0] != "-" || parts[1] != "-" {
			continue
		}
		p := parts[2]
		if _, isDel := state.Deleted[p]; isDel {
			continue
		}
		if _, isGL := gitlinkSet[p]; isGL {
			continue
		}
		isBin, probeErr := probeBlobBinary(ctx, git, headSHA, p)
		if probeErr != nil {
			return nil, RangeState{}, probeErr
		}
		if isBin {
			state.BinaryPaths = append(state.BinaryPaths, p)
		} else {
			state.BinarySuppressed = append(state.BinarySuppressed, p)
		}
	}
	sort.Strings(state.BinarySuppressed)
	sort.Strings(state.BinaryPaths)

	state.Empty = len(state.Changed) == 0
	return git, state, nil
}

// streamRangeDiffToVerifier pipes guarded `git diff` stdout directly into
// `dcverify check-stream`, preserving all proc.GitSession flags (`--no-renames`,
// `core.quotePath=false`, neutralized hooks, filter drivers, and ext-diff).
func streamRangeDiffToVerifier(
	ctx context.Context,
	in RangeInput,
	taskID string,
	binaryPlanned []string,
) (rigorOutcome, *dcverify.Result) {
	coverageReason := "coverage profile not supplied"
	if in.State.Empty {
		return rigorSkipped("no diff to check", "no diff to measure"), nil
	}

	baseSHA := in.State.BaseSHA
	if baseSHA == "" {
		baseSHA = in.BaseSHA
	}
	headSHA := in.State.HeadSHA
	if headSHA == "" {
		headSHA = in.HeadSHA
	}

	git, err := proc.NewGitSession(in.Root)
	if err != nil {
		return rigorUnavailable(taskID, coverageReason, err), nil
	}

	primaryArgs := []string{"-c", "core.quotePath=false", "diff", "--no-renames", baseSHA, headSHA}
	if len(in.State.BinarySuppressed) > 0 {
		primaryArgs = append(primaryArgs, "--", ".")
		for _, p := range in.State.BinarySuppressed {
			primaryArgs = append(primaryArgs, ":(top,exclude,literal)"+p)
		}
	}
	var textArgs []string
	if len(in.State.BinarySuppressed) > 0 {
		textArgs = append([]string{"-c", "core.quotePath=false", "diff", "--text", "--no-renames", baseSHA, headSHA}, literalSpec(in.State.BinarySuppressed, false)...)
	}

	pipeCtx, cancelPipe := context.WithCancel(ctx)
	defer cancelPipe()

	pr, pw := io.Pipe()
	gitErrCh := make(chan error, 1)

	go func() {
		defer pw.Close()
		runOne := func(args []string, needLeadingNewline bool) (bool, error) {
			cmd, cmdErr := git.Command(pipeCtx, args...)
			if cmdErr != nil {
				return false, cmdErr
			}
			var stderr proc.CappedBuffer
			stderr.Limit = 64 << 10
			tw := &trailingNewlineWriter{w: pw}
			if needLeadingNewline {
				if _, wErr := tw.Write([]byte{'\n'}); wErr != nil {
					return false, wErr
				}
			}
			cmd.Stdout = tw
			cmd.Stderr = &stderr
			cmd.WaitDelay = 2 * time.Second
			runErr, timedOut := proc.RunBounded(pipeCtx, cmd.Run)
			if timedOut {
				return tw.wrote && !tw.endedWithNewline, fmt.Errorf("git %s timed out", strings.Join(args, " "))
			}
			if runErr != nil {
				detail := strings.TrimSpace(string(stderr.Bytes()))
				if detail != "" {
					return tw.wrote && !tw.endedWithNewline, fmt.Errorf("git %s: %w: %s", strings.Join(args, " "), runErr, detail)
				}
				return tw.wrote && !tw.endedWithNewline, fmt.Errorf("git %s: %w", strings.Join(args, " "), runErr)
			}
			return tw.wrote && !tw.endedWithNewline, nil
		}

		needsNL, pErr := runOne(primaryArgs, false)
		if pErr != nil {
			_ = pw.CloseWithError(pErr)
			gitErrCh <- pErr
			return
		}
		if len(textArgs) > 0 {
			if _, tErr := runOne(textArgs, needsNL); tErr != nil {
				_ = pw.CloseWithError(tErr)
				gitErrCh <- tErr
				return
			}
		}
		gitErrCh <- nil
	}()

	result, verifyErr := in.Rigor.CheckStream(pipeCtx, dcverify.StreamRequest{
		DiffReader:   pr,
		Planned:      binaryPlanned,
		CoveragePath: in.CoveragePath,
	})
	_ = pr.Close()
	cancelPipe()
	gitErr := <-gitErrCh

	if gitErr != nil {
		return rigorUnavailable(taskID, coverageReason, gitErr), nil
	}
	if verifyErr != nil {
		return rigorUnavailable(taskID, coverageReason, verifyErr), nil
	}
	if result.FilesScanned == 0 && len(result.FilesSkipped) == 0 && len(in.State.Changed) > 0 {
		return rigorOutcome{
			gaps: []Gap{{
				ID:       StableGapID(taskID, "RIGOR"),
				Severity: "high",
				GapType:  "rigor_check_unavailable",
				TaskID:   taskID,
				Description: "The rigor gates (stub detection, secret scanning, diff coverage) " +
					"did not run: git named changed paths but the diff stream was empty, so those bytes were not scanned.",
				Evidence:       []string{fmt.Sprintf("changed paths with an empty diff: %d", len(in.State.Changed))},
				RecommendedFix: "Re-verify after the diff includes the changed contents.",
				Blocking:       true,
			}},
			applied:               []string{},
			coverageMeasured:      false,
			coverageSkippedReason: coverageReason,
		}, result
	}
	inner := Input{
		Root:         in.Root,
		GateMode:     in.GateMode,
		ChangedFiles: in.State.Changed,
		AddedFiles:   in.State.Added,
		DiffEmpty:    in.State.Empty,
		Rigor:        in.Rigor,
		CoveragePath: in.CoveragePath,
	}
	return rigorOutcomeFromResult(inner, taskID, result, coverageReason), result
}

func rigorUnavailable(taskID, coverageReason string, err error) rigorOutcome {
	return rigorOutcome{
		gaps: []Gap{{
			ID:       StableGapID(taskID, "RIGOR"),
			Severity: "high",
			GapType:  "rigor_check_unavailable",
			TaskID:   taskID,
			Description: "The rigor gates (stub detection, secret scanning, diff coverage) " +
				"were configured but could not run: " + err.Error(),
			Evidence: []string{"dcverify: " + err.Error()},
			RecommendedFix: "Repair or reinstall dcverify, then re-verify. Until it answers, " +
				"this diff has not been scanned for credentials or placeholders.",
			Blocking: true,
		}},
		applied:               []string{},
		coverageMeasured:      false,
		coverageSkippedReason: coverageReason,
	}
}

type trailingNewlineWriter struct {
	w                io.Writer
	wrote            bool
	endedWithNewline bool
}

func (t *trailingNewlineWriter) Write(p []byte) (int, error) {
	n, err := t.w.Write(p)
	if n > 0 {
		t.wrote = true
		t.endedWithNewline = p[n-1] == '\n'
	}
	return n, err
}

const budgetedRangeBatchSize = 128

// collectBudgetedRangeDiff runs a deterministic, risk-prioritized second pass
// when the full diff exceeds diffLimit. Priority tiers:
//  1. state.SensitiveFiles (lexicographically sorted; --text if also BinarySuppressed)
//  2. state.BinarySuppressed (remaining; --text; lexicographically sorted)
//  3. Non-generated source files (lexicographically sorted)
//  4. Remaining generated/lockfile/vendored paths (lexicographically sorted)
//
// Any path that does not fit within diffLimit is recorded in state.UnscannedPaths.
func collectBudgetedRangeDiff(ctx context.Context, git *proc.GitSession, baseSHA, headSHA string, state *RangeState, diffLimit int) error {
	state.DiffTooLarge = true
	state.Diff = ""
	state.UnscannedPaths = nil

	binarySuppressedSet := make(map[string]struct{}, len(state.BinarySuppressed))
	for _, p := range state.BinarySuppressed {
		binarySuppressedSet[p] = struct{}{}
	}

	assigned := make(map[string]struct{}, len(state.Changed))
	var tier0Normal, tier0Text, tier1Text, tier2Source, tier3Generated []string

	for _, p := range copySorted(state.SensitiveFiles) {
		if _, dup := assigned[p]; dup {
			continue
		}
		assigned[p] = struct{}{}
		if _, isBinSup := binarySuppressedSet[p]; isBinSup {
			tier0Text = append(tier0Text, p)
		} else {
			tier0Normal = append(tier0Normal, p)
		}
	}

	for _, p := range copySorted(state.BinarySuppressed) {
		if _, dup := assigned[p]; dup {
			continue
		}
		assigned[p] = struct{}{}
		tier1Text = append(tier1Text, p)
	}

	for _, p := range copySorted(state.Changed) {
		if _, dup := assigned[p]; dup {
			continue
		}
		assigned[p] = struct{}{}
		if isGeneratedOrLockfilePRPath(p) {
			tier3Generated = append(tier3Generated, p)
		} else {
			tier2Source = append(tier2Source, p)
		}
	}

	var combined strings.Builder
	var unscanned []string

	type tierSpec struct {
		paths []string
		text  bool
	}
	tiers := []tierSpec{
		{paths: tier0Normal, text: false},
		{paths: tier0Text, text: true},
		{paths: tier1Text, text: true},
		{paths: tier2Source, text: false},
		{paths: tier3Generated, text: false},
	}

	for _, t := range tiers {
		for start := 0; start < len(t.paths); start += budgetedRangeBatchSize {
			end := start + budgetedRangeBatchSize
			if end > len(t.paths) {
				end = len(t.paths)
			}
			if err := collectBudgetedRangeChunk(ctx, git, baseSHA, headSHA, t.paths[start:end], t.text, diffLimit, &combined, &unscanned); err != nil {
				return err
			}
		}
	}

	state.Diff = combined.String()
	state.UnscannedPaths = copySorted(unscanned)
	state.Empty = len(state.Changed) == 0 && strings.TrimSpace(state.Diff) == ""
	return nil
}

func collectBudgetedRangeChunk(ctx context.Context, git *proc.GitSession, baseSHA, headSHA string, paths []string, text bool, diffLimit int, combined *strings.Builder, unscanned *[]string) error {
	if len(paths) == 0 {
		return nil
	}
	sep := 0
	if combined.Len() > 0 && !strings.HasSuffix(combined.String(), "\n") {
		sep = 1
	}
	remaining := diffLimit - combined.Len() - sep
	if remaining <= 0 {
		*unscanned = append(*unscanned, paths...)
		return nil
	}

	args := []string{"-c", "core.quotePath=false", "diff"}
	if text {
		args = append(args, "--text")
	}
	args = append(args, "--no-renames", baseSHA, headSHA)
	args = append(args, literalSpec(paths, false)...)

	chunkBytes, err := runGit(ctx, git, remaining, args...)
	if errors.Is(err, ErrGitOutputTruncated) {
		if len(paths) == 1 {
			*unscanned = append(*unscanned, paths[0])
			return nil
		}
		mid := len(paths) / 2
		if err := collectBudgetedRangeChunk(ctx, git, baseSHA, headSHA, paths[:mid], text, diffLimit, combined, unscanned); err != nil {
			return err
		}
		return collectBudgetedRangeChunk(ctx, git, baseSHA, headSHA, paths[mid:], text, diffLimit, combined, unscanned)
	}
	if err != nil {
		return err
	}
	if len(chunkBytes) > 0 {
		if sep == 1 {
			combined.WriteByte('\n')
		}
		combined.Write(chunkBytes)
	}
	return nil
}

// probeBlobBinary inspects the first binaryProbeBytes of headSHA:path for a NUL byte.
func probeBlobBinary(ctx context.Context, git *proc.GitSession, headSHA, path string) (bool, error) {
	readCtx, cancel := context.WithTimeout(ctx, gitReadBound)
	defer cancel()
	res, err := git.Run(readCtx, binaryProbeBytes, "cat-file", "blob", headSHA+":"+path)
	if err != nil {
		return false, fmt.Errorf("inspecting blob %s at %s: %w", path, headSHA, err)
	}
	return bytes.IndexByte(res.Stdout, 0) >= 0, nil
}

// rangeMovedGitlinks parses `git diff --raw -z --no-abbrev --no-renames base head`
// for records where either side is a gitlink (mode 160000).
func rangeMovedGitlinks(ctx context.Context, git *proc.GitSession, baseSHA, headSHA string) ([]proc.GitlinkChange, error) {
	rawOut, err := runGit(ctx, git, gitListingLimit, "diff", "--raw", "-z", "--no-abbrev", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return nil, err
	}
	if len(rawOut) == 0 {
		return nil, nil
	}
	fields := strings.Split(string(rawOut), "\x00")
	if n := len(fields); n > 0 && fields[n-1] == "" {
		fields = fields[:n-1]
	}
	const gitlinkMode = "160000"
	const zeroMode = "000000"
	var moved []proc.GitlinkChange
	for i := 0; i < len(fields); {
		hdr := fields[i]
		i++
		if !strings.HasPrefix(hdr, ":") {
			return nil, fmt.Errorf("git diff --raw returned unexpected record %q", hdr)
		}
		parts := strings.Fields(hdr[1:])
		if len(parts) < 5 {
			return nil, fmt.Errorf("git diff --raw returned short header %q", hdr)
		}
		oldMode, newMode, status := parts[0], parts[1], parts[4]
		needPaths := 1
		if len(status) > 0 && (status[0] == 'R' || status[0] == 'C') {
			needPaths = 2
		}
		if i+needPaths > len(fields) {
			return nil, fmt.Errorf("git diff --raw ended inside record for status %q", status)
		}
		p := fields[i+needPaths-1]
		i += needPaths
		if oldMode != gitlinkMode && newMode != gitlinkMode {
			continue
		}
		var shape string
		switch {
		case oldMode == gitlinkMode && newMode == gitlinkMode:
			shape = proc.GitlinkMoved
		case oldMode == zeroMode:
			shape = proc.GitlinkAdded
		case newMode == zeroMode:
			shape = proc.GitlinkDeleted
		case oldMode == gitlinkMode:
			shape = proc.GitlinkSubmoduleToFile
		default:
			shape = proc.GitlinkFileToSubmodule
		}
		moved = append(moved, proc.GitlinkChange{Path: p, Shape: shape})
	}
	sort.Slice(moved, func(i, j int) bool {
		if moved[i].Path != moved[j].Path {
			return moved[i].Path < moved[j].Path
		}
		return moved[i].Shape < moved[j].Shape
	})
	return moved, nil
}

// NormalizeRangeMode validates and normalizes an explicit PR gate mode.
// Empty defaults to "enforce". Unknown spellings are refused (fail closed).
func NormalizeRangeMode(mode string) (string, error) {
	m := strings.TrimSpace(strings.ToLower(mode))
	switch m {
	case "", "enforce":
		return "enforce", nil
	case "advisory", "warn":
		return "advisory", nil
	case "off":
		return "off", nil
	default:
		return "", fmt.Errorf("invalid gate mode %q: expected enforce, advisory, or off", mode)
	}
}

// RunRange runs static diff verification over a commit range without task
// semantics (no orphan_diff, no task-scoped dependency_risk blocks, no shell
// verification commands, no AllowNoRigor).
func RunRange(ctx context.Context, in RangeInput) RangeResult {
	mode, err := NormalizeRangeMode(in.GateMode)
	if err != nil {
		return RangeResult{
			Status:           "error",
			Passed:           false,
			GateMode:         in.GateMode,
			BaseSHA:          in.BaseSHA,
			HeadSHA:          in.HeadSHA,
			RigorError:       true,
			RigorErrorCode:   RangeErrInvalidMode,
			RigorErrorDetail: err.Error(),
			Gaps:             []Gap{},
			RigorApplied:     []string{},
			Degraded:         []RangeDegraded{},
		}
	}

	res := RangeResult{
		GateMode:         mode,
		BaseSHA:          in.BaseSHA,
		HeadSHA:          in.HeadSHA,
		DiffEmpty:        in.State.Empty,
		ChangedFiles:     copySorted(in.State.Changed),
		UnscannedPaths:   copySorted(in.State.UnscannedPaths),
		SensitiveFiles:   copySorted(in.State.SensitiveFiles),
		DependencyFiles:  copySorted(in.State.DependencyFiles),
		BinarySuppressed: copySorted(in.State.BinarySuppressed),
		BinaryPaths:      copySorted(in.State.BinaryPaths),
		MovedGitlinks:    append([]proc.GitlinkChange(nil), in.State.MovedGitlinks...),
		Gaps:             []Gap{},
		StubAllowed:      []Gap{},
		RigorApplied:     []string{},
		Degraded:         []RangeDegraded{},
	}

	if mode == "off" {
		res.Status = "skipped"
		res.Passed = false
		return res
	}

	const taskID = "PR"

	if in.GitErr != nil {
		g := gitStateGap(taskID, in.GitErr)
		res.Status = "error"
		res.Passed = false
		res.RigorError = true
		if errors.Is(in.GitErr, ErrDirtyTrackedWorktree) {
			res.RigorErrorCode = RangeErrDirtyWorktree
		} else {
			res.RigorErrorCode = RangeErrGitError
		}
		res.RigorErrorDetail = in.GitErr.Error()
		res.Gaps = NormalizeGaps([]Gap{g})
		res.BlockingGapCount = 1
		res.HardSafetyCount = 1
		return res
	}

	var gaps []Gap
	var meta runMeta
	meta.GateMode = mode
	meta.DiffEmpty = in.State.Empty

	// Record structural range degradations first (these hold regardless of
	// dcverify findings).
	if in.State.DiffTooLarge {
		res.Degraded = append(res.Degraded, RangeDegraded{
			Code:   DegradedDiffTooLarge,
			Detail: fmt.Sprintf("unscanned_paths=%d", len(in.State.UnscannedPaths)),
		})
		if len(in.State.UnscannedPaths) > 0 {
			meta.DegradedReasons = append(meta.DegradedReasons, fmt.Sprintf("%s (%d unscanned path(s))", diffTooLargeError{}.Error(), len(in.State.UnscannedPaths)))
		} else {
			meta.DegradedReasons = append(meta.DegradedReasons, diffTooLargeError{}.Error())
		}
	}
	for _, gl := range in.State.MovedGitlinks {
		res.Degraded = append(res.Degraded, RangeDegraded{
			Code:   DegradedGitlinkMoved,
			Path:   gl.Path,
			Detail: gl.Shape,
		})
	}
	meta.DegradedReasons = append(meta.DegradedReasons, gitlinkReasons(in.State.MovedGitlinks)...)
	for _, p := range in.State.BinarySuppressed {
		res.Degraded = append(res.Degraded, RangeDegraded{
			Code: DegradedBinaryDiffSuppressed,
			Path: p,
		})
		meta.DegradedReasons = append(meta.DegradedReasons, "diff suppressed as binary on text path: "+toolStatePath(p))
	}
	for _, p := range in.State.SensitiveFiles {
		res.Degraded = append(res.Degraded, RangeDegraded{
			Code: DegradedSensitivePathChanged,
			Path: p,
		})
		meta.DegradedReasons = append(meta.DegradedReasons, "sensitive configuration or workflow path changed: "+toolStatePath(p))
	}

	// Never skip dcverify silently in PR gate: missing dcverify is always an error.
	if in.Rigor == nil {
		res.RigorError = true
		res.RigorErrorCode = RangeErrDCVerifyMissing
		res.RigorErrorDetail = "dcverify binary not configured"
		gaps = append(gaps, Gap{
			ID:             StableGapID(taskID, "RIGOR"),
			Severity:       "high",
			GapType:        "rigor_check_unavailable",
			TaskID:         taskID,
			Description:    "dcverify binary is not configured; PR gate requires secret_scan and stub_detection.",
			Evidence:       []string{"dcverify: missing"},
			RecommendedFix: "Install dcverify and pass --dcverify or ensure it is on PATH outside the repository.",
			Blocking:       true,
		})
	} else if !in.State.DiffTooLarge || strings.TrimSpace(in.State.Diff) != "" {
		// Pass BinaryPaths as planned so dcverify reads and secret-scans the
		// post-image bytes of binary sections from the clean working tree
		// (same pattern as addToolStateSecretScan's ToolStateBinaryPaths).
		// Cap at maxToolStateBinaryPaths and degrade any overflow so no binary
		// path is silently skipped.
		binaryPlanned := copySorted(in.State.BinaryPaths)
		if in.State.DiffTooLarge && len(in.State.UnscannedPaths) > 0 {
			unscannedSet := make(map[string]struct{}, len(in.State.UnscannedPaths))
			for _, p := range in.State.UnscannedPaths {
				unscannedSet[p] = struct{}{}
			}
			filtered := binaryPlanned[:0]
			for _, p := range binaryPlanned {
				if _, skip := unscannedSet[p]; !skip {
					filtered = append(filtered, p)
				}
			}
			binaryPlanned = filtered
		}
		if len(binaryPlanned) > maxToolStateBinaryPaths {
			for _, extra := range binaryPlanned[maxToolStateBinaryPaths:] {
				res.Degraded = append(res.Degraded, RangeDegraded{
					Code: DegradedBinarySecretScanSkipped,
					Path: extra,
				})
				meta.DegradedReasons = append(meta.DegradedReasons, "secret scan did not read binary file past path cap: "+toolStatePath(extra))
			}
			binaryPlanned = binaryPlanned[:maxToolStateBinaryPaths]
		}
		devMapCone := in.DevMapCone
		if devMapCone == nil && in.DevMap != nil {
			devMapCone = CollectDevMapCone(ctx, in.DevMap, in.Root, in.State.Changed, in.PlannedFiles, in.BaseSHA)
		}
		if devMapCone != nil {
			cone := VerifyDevMapCone(taskID, *devMapCone)
			gaps = append(gaps, cone.Gaps...)
			meta.DegradedReasons = append(meta.DegradedReasons, cone.DegradedReasons...)
			for _, reason := range cone.DegradedReasons {
				res.Degraded = append(res.Degraded, RangeDegraded{
					Code:   DegradedDevMapConeIncomplete,
					Detail: reason,
				})
			}
		}
		var rigor rigorOutcome
		var streamRes *dcverify.Result
		if in.State.StreamDiff {
			rigor, streamRes = streamRangeDiffToVerifier(ctx, in, taskID, binaryPlanned)
		} else {
			inner := Input{
				Root:         in.Root,
				GateMode:     mode,
				ChangedFiles: in.State.Changed,
				AddedFiles:   in.State.Added,
				DiffContent:  in.State.Diff,
				DiffEmpty:    in.State.Empty,
				Rigor:        in.Rigor,
				CoveragePath: in.CoveragePath,
				DevMapCone:   devMapCone,
			}
			rigor = runDiffRigorGates(ctx, inner, taskID, binaryPlanned)
		}
		if streamRes != nil && (!streamRes.ScanComplete || len(streamRes.FilesSkipped) > 0) {
			if len(streamRes.FilesSkipped) == 0 {
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedDiffTooLarge})
				meta.DegradedReasons = append(meta.DegradedReasons, "diff stream did not complete: one or more files exceeded per-file size cap")
			} else {
				for _, skipped := range streamRes.FilesSkipped {
					res.Degraded = append(res.Degraded, RangeDegraded{
						Code: DegradedDiffTooLarge,
						Path: skipped,
					})
					meta.DegradedReasons = append(meta.DegradedReasons, "diff section exceeded per-file size cap and was skipped: "+toolStatePath(skipped))
				}
			}
		}
		gaps = append(gaps, rigor.gaps...)
		res.RigorApplied = append([]string(nil), rigor.applied...)
		res.CoverageMeasured = rigor.coverageMeasured
		res.CoverageSkippedReason = rigor.coverageSkippedReason
		meta.RigorApplied = rigor.applied
		meta.RigorSkippedReason = rigor.skippedReason
		meta.CoverageMeasured = rigor.coverageMeasured
		meta.CoverageSkippedReason = rigor.coverageSkippedReason
		meta.DegradedReasons = append(meta.DegradedReasons, rigor.degradedReasons...)

		for _, reason := range rigor.degradedReasons {
			switch {
			case strings.HasPrefix(reason, "secret scan did not read "):
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedBinarySecretScanSkipped})
			default:
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedStubASTFallback})
			}
		}

		// Detect dcverify errors or empty diff with changed paths.
		for _, g := range rigor.gaps {
			if g.GapType == "rigor_check_unavailable" {
				res.RigorError = true
				if (!in.State.StreamDiff && strings.TrimSpace(in.State.Diff) == "" && len(in.State.Changed) > 0) ||
					(streamRes != nil && streamRes.FilesScanned == 0 && len(streamRes.FilesSkipped) == 0 && len(in.State.Changed) > 0) {
					res.RigorErrorCode = RangeErrEmptyDiffWithPaths
				} else {
					res.RigorErrorCode = RangeErrDCVerifyFailed
				}
				res.RigorErrorDetail = g.Description
				break
			}
		}

		// Fail closed if secret_scan or stub_detection did not run on a non-empty diff.
		if !in.State.Empty && !res.RigorError {
			if !hasGate(rigor.applied, dcverify.GateSecretScan) || !hasGate(rigor.applied, dcverify.GateStubDetection) {
				res.RigorError = true
				res.RigorErrorCode = RangeErrRequiredGatesAbsent
				res.RigorErrorDetail = fmt.Sprintf("required rigor gates missing from applied=%v", rigor.applied)
				gaps = append(gaps, Gap{
					ID:             StableGapID(taskID, "RIGOR-MISSING-GATES"),
					Severity:       "high",
					GapType:        "rigor_check_unavailable",
					TaskID:         taskID,
					Description:    "Required rigor gates (secret_scan, stub_detection) were not both reported as applied.",
					Evidence:       []string{res.RigorErrorDetail},
					RecommendedFix: "Upgrade or repair dcverify so both secret_scan and stub_detection run.",
					Blocking:       true,
				})
			} else if !hasGate(rigor.applied, dcverify.GateAssertFreeTest) {
				// Language with no AST stub checks (StubASTParsedFiles == 0):
				// listed as not applicable, NOT degraded.
				res.StubASTNotApplicable = true
			}
		}
	} else {
		// DiffTooLarge with empty budgeted diff: coverage and rigor did not run.
		res.CoverageSkippedReason = "diff exceeded size limit"
	}

	gaps = NormalizeGaps(gaps)
	status, passed, verdictDegraded := Verdict(gaps, meta)
	demoted := DemoteForMode(gaps, mode)

	for _, g := range demoted {
		if g.Blocking {
			res.BlockingGapCount++
			if gating.IsHardSafetyGap(g.GapType) {
				res.HardSafetyCount++
			}
		}
		if g.GapType == "stub_declared" {
			res.StubAllowedCount++
			res.StubAllowed = append(res.StubAllowed, g)
		}
	}

	res.Gaps = demoted
	res.Degraded = sortDegraded(res.Degraded)
	if len(verdictDegraded) > 0 {
		res.DegradedReasons = verdictDegraded
	} else if len(meta.DegradedReasons) > 0 {
		res.DegradedReasons = append([]string(nil), meta.DegradedReasons...)
	}

	switch {
	case res.RigorError:
		res.Status = "error"
		res.Passed = false
	case status == "blocked":
		res.Status = "blocked"
		res.Passed = false
	case len(res.Degraded) > 0 || status == "degraded":
		res.Status = "degraded"
		res.Passed = false
	default:
		res.Status = "verified"
		res.Passed = passed
	}
	return res
}

func hasGate(applied []string, want string) bool {
	for _, g := range applied {
		if g == want {
			return true
		}
	}
	return false
}

func copySorted(in []string) []string {
	if len(in) == 0 {
		return []string{}
	}
	out := append([]string(nil), in...)
	sort.Strings(out)
	return out
}

func sortDegraded(in []RangeDegraded) []RangeDegraded {
	if len(in) == 0 {
		return []RangeDegraded{}
	}
	out := append([]RangeDegraded(nil), in...)
	sort.Slice(out, func(i, j int) bool {
		if out[i].Code != out[j].Code {
			return out[i].Code < out[j].Code
		}
		if out[i].Path != out[j].Path {
			return out[i].Path < out[j].Path
		}
		return out[i].Detail < out[j].Detail
	})
	return out
}
