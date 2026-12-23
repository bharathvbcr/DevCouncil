package verify

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"sort"
	"strings"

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
	DegradedCoverageNotMeasured     = "coverage_not_measured"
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
	Root             string
	BaseSHA          string
	HeadSHA          string
	GateMode         string
	State            RangeState
	GitErr           error
	Rigor            *dcverify.Client
	CoveragePath     string
	DevMap           *devmap.Client
	PlannedFiles     []dc.PlannedFile
	DevMapCone       *DevMapConeEvidence
	EnforceCoverage  bool
	MinCoverageRatio float64
}

// RangeResult is the deterministic outcome of verifying a commit range.
type RangeResult struct {
	Status   string `json:"status"`
	Passed   bool   `json:"passed"`
	GateMode string `json:"gate_mode"`
	BaseSHA  string `json:"base_sha"`
	HeadSHA  string `json:"head_sha"`

	DiffEmpty         bool                 `json:"diff_empty"`
	ChangedFiles      []string             `json:"changed_files,omitempty"`
	FirstChangedLines map[string]int       `json:"first_changed_lines,omitempty"`
	UnscannedPaths    []string             `json:"unscanned_paths,omitempty"`
	SensitiveFiles    []string             `json:"sensitive_files,omitempty"`
	DependencyFiles   []string             `json:"dependency_files,omitempty"`
	BinarySuppressed  []string             `json:"binary_suppressed,omitempty"`
	BinaryPaths       []string             `json:"binary_paths,omitempty"`
	MovedGitlinks     []proc.GitlinkChange `json:"moved_gitlinks,omitempty"`

	Gaps             []Gap `json:"gaps,omitempty"`
	BlockingGapCount int   `json:"blocking_gap_count"`
	HardSafetyCount  int   `json:"hard_safety_count"`
	StubAllowedCount int   `json:"stub_allowed_count"`
	StubAllowed      []Gap `json:"stub_allowed,omitempty"`

	RigorApplied         []string `json:"rigor_applied,omitempty"`
	RigorError           bool     `json:"rigor_error"`
	RigorErrorCode       string   `json:"rigor_error_code,omitempty"`
	RigorErrorDetail     string   `json:"rigor_error_detail,omitempty"`
	StubASTNotApplicable bool     `json:"stub_ast_not_applicable"`

	CoverageMeasured      bool   `json:"coverage_measured"`
	CoverageSkippedReason string `json:"coverage_skipped_reason,omitempty"`

	Degraded        []RangeDegraded `json:"degraded,omitempty"`
	DegradedReasons []string        `json:"degraded_reasons,omitempty"`
	Checks          []CheckStatus   `json:"checks,omitempty"`
}

// PrecomputedRangeHandoff is the validated handoff payload written by Stage 2
// (`prgateapp`) outside the untrusted checkout and consumed by Stage 3
// (`devcouncil pr-gate --precomputed-verify-json`) so `dcverify` is not
// executed twice on the same commit range.
type PrecomputedRangeHandoff struct {
	BaseSHA      string      `json:"base_sha"`
	MergeBaseSHA string      `json:"merge_base_sha"`
	HeadSHA      string      `json:"head_sha"`
	GateMode     string      `json:"gate_mode"`
	Result       RangeResult `json:"result"`
}

// ParseFirstChangedLines extracts the first positive new-side line number for
// each changed file in a unified git diff. Returns nil when no positive lines
// are found.
func ParseFirstChangedLines(diff string) map[string]int {
	if strings.TrimSpace(diff) == "" {
		return nil
	}
	out := make(map[string]int)
	curFile := ""
	curLine := 0
	for _, raw := range strings.Split(strings.ReplaceAll(diff, "\r\n", "\n"), "\n") {
		if strings.HasPrefix(raw, "diff --git ") {
			curFile = ""
			curLine = 0
			continue
		}
		if strings.HasPrefix(raw, "+++ b/") {
			curFile = normalizeSlashPath(strings.TrimPrefix(raw, "+++ b/"))
			curLine = 0
			continue
		}
		if strings.HasPrefix(raw, "+++ /dev/null") {
			curFile = ""
			curLine = 0
			continue
		}
		if curFile == "" {
			continue
		}
		if strings.HasPrefix(raw, "@@ ") {
			plus := strings.Index(raw, " +")
			if plus < 0 {
				continue
			}
			rest := raw[plus+2:]
			end := strings.IndexAny(rest, ", ")
			if end < 0 {
				continue
			}
			n := 0
			for i := 0; i < end; i++ {
				c := rest[i]
				if c < '0' || c > '9' {
					n = 0
					break
				}
				n = n*10 + int(c-'0')
			}
			curLine = n
			if n > 0 {
				if _, exists := out[curFile]; !exists {
					out[curFile] = n
				}
			}
			continue
		}
		if curLine > 0 {
			if strings.HasPrefix(raw, "+") && !strings.HasPrefix(raw, "+++") {
				if prev, exists := out[curFile]; !exists || prev == 0 {
					out[curFile] = curLine
				}
				curLine++
			} else if strings.HasPrefix(raw, " ") {
				curLine++
			}
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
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

// codeOrPthExtensions is the shared allowlist of executable/source and Python
// `.pth` hook extensions that must fail closed when git marks a diff section
// as binary. Kept in lockstep with Rust's BINARY_CODE_OR_PTH_EXTENSIONS in
// rust/dc-verify/src/rigor.rs and verified against protocols/code-extensions/v1.json.
var codeOrPthExtensions = []string{
	".go", ".rs", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts",
	".java", ".kt", ".kts", ".scala", ".swift", ".rb", ".php", ".cs", ".c", ".cc", ".cpp", ".h",
	".hpp", ".sh", ".bash", ".zsh", ".ps1", ".pl", ".lua", ".pth",
}

// IsCodeOrPthPath reports whether path has an executable/source or `.pth`
// extension that must fail closed when git marks its diff as binary.
func IsCodeOrPthPath(path string) bool {
	lower := strings.ToLower(path)
	for _, ext := range codeOrPthExtensions {
		if strings.HasSuffix(lower, ext) {
			return true
		}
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
// signals, sensitive/dependency paths, and the unified diff for baseSHA..headSHA.
func CollectRangeState(ctx context.Context, root, baseSHA, headSHA string) (RangeState, error) {
	return collectRangeStateWithLimit(ctx, root, baseSHA, headSHA, gitDiffLimit)
}

func collectRangeStateWithLimit(ctx context.Context, root, baseSHA, headSHA string, diffLimit int) (RangeState, error) {
	if !gitrev.IsFullSHA(baseSHA) {
		return RangeState{}, fmt.Errorf("base revision %q is not a full commit SHA", baseSHA)
	}
	if !gitrev.IsFullSHA(headSHA) {
		return RangeState{}, fmt.Errorf("head revision %q is not a full commit SHA", headSHA)
	}
	git, err := proc.NewGitSession(root)
	if err != nil {
		return RangeState{}, err
	}
	ctx, cancel := proc.WithWalkBudget(ctx)
	defer cancel()

	// Require a clean tracked working tree before collecting range state:
	// dcverify reads post-image bytes for binary diff sections from the working
	// tree, and devmap indexes the working tree. Untracked files (such as
	// devmap's local index) are excluded via --untracked-files=no.
	statusOut, err := runGit(ctx, git, gitListingLimit, "status", "--porcelain", "--untracked-files=no")
	if err != nil {
		return RangeState{}, err
	}
	if len(bytes.TrimSpace(statusOut)) > 0 {
		return RangeState{}, ErrDirtyTrackedWorktree
	}

	state := RangeState{
		BaseSHA: baseSHA,
		HeadSHA: headSHA,
		Added:   map[string]struct{}{},
		Deleted: map[string]struct{}{},
	}

	nameOut, err := runGit(ctx, git, gitListingLimit, "diff", "--name-status", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return RangeState{}, err
	}
	entries, err := parseNameStatus(nameOut)
	if err != nil {
		return RangeState{}, err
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
		return RangeState{}, err
	}
	state.MovedGitlinks = moved
	gitlinkSet := make(map[string]struct{}, len(moved))
	for _, g := range moved {
		gitlinkSet[g.Path] = struct{}{}
	}

	if len(state.Changed) == 0 {
		state.Empty = true
		return state, nil
	}

	// Detect binary sections from --numstat (`-\t-\t<path>`). Any non-deleted,
	// non-gitlink path whose blob at headSHA contains no NUL byte in its first
	// binaryProbeBytes was suppressed by `.gitattributes` (`-diff`/`binary`)
	// and is re-diffed with `--text`. Any NUL-containing blob stays in
	// BinaryPaths (for dcverify post-image scanning rather than `--text`
	// re-diffing), and if its path has a code or `.pth` extension it is ALSO
	// recorded in BinarySuppressed so range verification fails closed.
	var textSuppressed []string
	numstatOut, err := runGit(ctx, git, gitListingLimit, "diff", "--numstat", "-z", "--no-renames", baseSHA, headSHA)
	if err != nil {
		return RangeState{}, err
	}
	for _, record := range bytes.Split(numstatOut, []byte{0}) {
		if len(record) == 0 {
			continue
		}
		parts := strings.SplitN(string(record), "\t", 3)
		if len(parts) != 3 || parts[2] == "" {
			return RangeState{}, errors.New("git diff --numstat returned an unreadable record")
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
			return RangeState{}, probeErr
		}
		if isBin {
			state.BinaryPaths = append(state.BinaryPaths, p)
			if IsCodeOrPthPath(p) {
				state.BinarySuppressed = append(state.BinarySuppressed, p)
			}
		} else {
			textSuppressed = append(textSuppressed, p)
			state.BinarySuppressed = append(state.BinarySuppressed, p)
		}
	}
	sort.Strings(textSuppressed)
	sort.Strings(state.BinarySuppressed)
	sort.Strings(state.BinaryPaths)

	// Collect unified diff. Exclude text paths suppressed by attributes from
	// the primary pass and re-diff them with `--text` so each path appears at
	// most once in the combined diff (dcverify rejects duplicate path sections)
	// while still scanning lines hidden behind `.gitattributes -diff`.
	// NUL-containing blobs (including binary-marked code/`.pth` paths) stay in
	// the primary pass as binary markers so dcverify scans their post-images
	// without injecting raw NUL bytes into unified diff parsing.
	primaryArgs := []string{"-c", "core.quotePath=false", "diff", "--no-renames", baseSHA, headSHA}
	if len(textSuppressed) > 0 {
		primaryArgs = append(primaryArgs, "--", ".")
		for _, p := range textSuppressed {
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

	if len(textSuppressed) > 0 {
		remaining := diffLimit - combined.Len()
		if remaining <= 0 {
			if err := collectBudgetedRangeDiff(ctx, git, baseSHA, headSHA, &state, diffLimit); err != nil {
				return RangeState{}, err
			}
			return state, nil
		}
		textArgs := append([]string{"-c", "core.quotePath=false", "diff", "--text", "--no-renames", baseSHA, headSHA}, literalSpec(textSuppressed, false)...)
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
	binaryPathsSet := make(map[string]struct{}, len(state.BinaryPaths))
	for _, p := range state.BinaryPaths {
		binaryPathsSet[p] = struct{}{}
	}

	assigned := make(map[string]struct{}, len(state.Changed))
	var tier0Normal, tier0Text, tier1Normal, tier1Text, tier2Source, tier3Generated []string

	for _, p := range copySorted(state.SensitiveFiles) {
		if _, dup := assigned[p]; dup {
			continue
		}
		assigned[p] = struct{}{}
		_, isBinSup := binarySuppressedSet[p]
		_, isBin := binaryPathsSet[p]
		if isBinSup && !isBin {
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
		if _, isBin := binaryPathsSet[p]; isBin {
			tier1Normal = append(tier1Normal, p)
		} else {
			tier1Text = append(tier1Text, p)
		}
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
		{paths: tier1Normal, text: false},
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
			Checks:           buildRangeNotRunChecks(RangeErrInvalidMode),
		}
	}

	res := RangeResult{
		GateMode:          mode,
		BaseSHA:           in.BaseSHA,
		HeadSHA:           in.HeadSHA,
		DiffEmpty:         in.State.Empty,
		ChangedFiles:      copySorted(in.State.Changed),
		FirstChangedLines: ParseFirstChangedLines(in.State.Diff),
		UnscannedPaths:    copySorted(in.State.UnscannedPaths),
		SensitiveFiles:    copySorted(in.State.SensitiveFiles),
		DependencyFiles:   copySorted(in.State.DependencyFiles),
		BinarySuppressed:  copySorted(in.State.BinarySuppressed),
		BinaryPaths:       copySorted(in.State.BinaryPaths),
		MovedGitlinks:     append([]proc.GitlinkChange(nil), in.State.MovedGitlinks...),
		Gaps:              []Gap{},
		StubAllowed:       []Gap{},
		RigorApplied:      []string{},
		Degraded:          []RangeDegraded{},
		Checks:            []CheckStatus{},
	}

	if mode == "off" {
		res.Status = "skipped"
		res.Passed = false
		res.Checks = buildRangeNotRunChecks("gate_mode_off")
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
		res.Checks = buildRangeNotRunChecks(res.RigorErrorCode)
		return res
	}

	var gaps []Gap
	var meta runMeta
	var devMapConeRan bool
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
	suppressedSeen := make(map[string]struct{}, len(in.State.BinarySuppressed))
	var suppressedPaths []string
	for _, p := range in.State.BinarySuppressed {
		if _, dup := suppressedSeen[p]; !dup {
			suppressedSeen[p] = struct{}{}
			suppressedPaths = append(suppressedPaths, p)
		}
	}
	for _, p := range in.State.BinaryPaths {
		if IsCodeOrPthPath(p) {
			if _, dup := suppressedSeen[p]; !dup {
				suppressedSeen[p] = struct{}{}
				suppressedPaths = append(suppressedPaths, p)
			}
		}
	}
	sort.Strings(suppressedPaths)
	res.BinarySuppressed = copySorted(suppressedPaths)
	for _, p := range suppressedPaths {
		res.Degraded = append(res.Degraded, RangeDegraded{
			Code: DegradedBinaryDiffSuppressed,
			Path: p,
		})
		meta.DegradedReasons = append(meta.DegradedReasons, "diff suppressed as binary on text or code path: "+toolStatePath(p))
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
		// Pass BinaryPaths as planned so dcverify reads and scans the
		// post-image bytes of binary sections from the clean working tree
		// (same pattern as addToolStateSecretScan's ToolStateBinaryPaths).
		// Prioritize binary-marked code and `.pth` paths ahead of non-code
		// binaries before capping at maxToolStateBinaryPaths, and degrade any
		// overflow so no binary path is silently skipped.
		binaryPlanned := prioritizeBinaryPaths(in.State.BinaryPaths)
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
		var verifyCfg VerificationConfig
		if in.EnforceCoverage {
			verifyCfg.DiffCoverage = DiffCoverageConfig{
				Enforce:    true,
				Measure:    true,
				MeasureSet: true,
				MinRatio:   in.MinCoverageRatio,
			}
		}
		inner := Input{
			Root:               in.Root,
			GateMode:           mode,
			ChangedFiles:       in.State.Changed,
			AddedFiles:         in.State.Added,
			DiffContent:        in.State.Diff,
			DiffEmpty:          in.State.Empty,
			Rigor:              in.Rigor,
			CoveragePath:       in.CoveragePath,
			DevMapCone:         devMapCone,
			VerificationConfig: verifyCfg,
		}
		if inner.DevMapCone != nil {
			devMapConeRan = true
			cone := VerifyDevMapCone(taskID, *inner.DevMapCone)
			gaps = append(gaps, cone.Gaps...)
			meta.DegradedReasons = append(meta.DegradedReasons, cone.DegradedReasons...)
			for _, reason := range cone.DegradedReasons {
				res.Degraded = append(res.Degraded, RangeDegraded{
					Code:   DegradedDevMapConeIncomplete,
					Detail: reason,
				})
			}
		}
		rigor := runDiffRigorGates(ctx, inner, taskID, binaryPlanned)
		gaps = append(gaps, rigor.gaps...)
		res.RigorApplied = append([]string(nil), rigor.applied...)
		res.CoverageMeasured = rigor.coverageMeasured
		res.CoverageSkippedReason = rigor.coverageSkippedReason
		meta.RigorApplied = rigor.applied
		meta.RigorSkippedReason = rigor.skippedReason
		meta.CoverageEnforced = in.EnforceCoverage
		meta.CoverageMeasured = rigor.coverageMeasured
		meta.CoverageSkippedReason = rigor.coverageSkippedReason
		meta.DegradedReasons = append(meta.DegradedReasons, rigor.degradedReasons...)

		for _, reason := range rigor.degradedReasons {
			switch {
			case strings.HasPrefix(reason, "secret scan did not read "):
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedBinarySecretScanSkipped})
			case strings.HasPrefix(reason, "diff coverage enforcement "):
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedCoverageNotMeasured})
			default:
				res.Degraded = append(res.Degraded, RangeDegraded{Code: DegradedStubASTFallback})
			}
		}

		// Detect dcverify errors or empty diff with changed paths.
		for _, g := range rigor.gaps {
			if g.GapType == "rigor_check_unavailable" {
				res.RigorError = true
				if strings.TrimSpace(in.State.Diff) == "" && len(in.State.Changed) > 0 {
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
	res.Checks = buildRangeChecks(in, res, devMapConeRan)
	return res
}

func buildRangeNotRunChecks(reason string) []CheckStatus {
	if reason == "" {
		reason = "not_run"
	}
	return SortCheckStatuses([]CheckStatus{
		{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotRun, Reason: reason},
		{Name: "binary_secret_scan", Status: CheckStatusNotRun, Reason: reason},
		{Name: "devmap_cone", Status: CheckStatusNotRun, Reason: reason},
		{Name: dcverify.GateDiffCoverage, Status: CheckStatusNotRun, Reason: reason},
		{Name: dcverify.GateSecretScan, Status: CheckStatusNotRun, Reason: reason},
		{Name: dcverify.GateStubDetection, Status: CheckStatusNotRun, Reason: reason},
	})
}

func buildRangeChecks(in RangeInput, res RangeResult, devMapConeRan bool) []CheckStatus {
	diffSkippedTooLarge := in.Rigor != nil && in.State.DiffTooLarge && strings.TrimSpace(in.State.Diff) == ""
	rigorReason := rangeRigorErrorReason(res.RigorErrorCode)

	hasGapType := func(gapType string) bool {
		for _, g := range res.Gaps {
			if g.GapType == gapType {
				return true
			}
		}
		return false
	}
	hasBinarySecretGap := func() bool {
		if len(in.State.BinaryPaths) == 0 {
			return false
		}
		binSet := make(map[string]struct{}, len(in.State.BinaryPaths))
		for _, p := range in.State.BinaryPaths {
			binSet[p] = struct{}{}
		}
		for _, g := range res.Gaps {
			if g.GapType == "security_risk" && g.File != nil {
				if _, ok := binSet[*g.File]; ok {
					return true
				}
			}
		}
		return false
	}
	hasDegraded := func(code string) bool {
		for _, d := range res.Degraded {
			if d.Code == code {
				return true
			}
		}
		return false
	}

	checks := make([]CheckStatus, 0, 6)

	// 1. secret_scan
	switch {
	case in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case in.State.Empty:
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusNotApplicable, Reason: "diff_empty"})
	case !hasGate(res.RigorApplied, dcverify.GateSecretScan):
		reason := rigorReason
		if !res.RigorError {
			reason = "gate_not_reported"
		}
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusNotRun, Reason: reason})
	case hasGapType("security_risk"):
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusFailed, Reason: "security_risk"})
	default:
		checks = append(checks, CheckStatus{Name: dcverify.GateSecretScan, Status: CheckStatusPassed})
	}

	// 2. stub_detection
	switch {
	case in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case in.State.Empty:
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusNotApplicable, Reason: "diff_empty"})
	case !hasGate(res.RigorApplied, dcverify.GateStubDetection):
		reason := rigorReason
		if !res.RigorError {
			reason = "gate_not_reported"
		}
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusNotRun, Reason: reason})
	case hasGapType("stub_detected"):
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusFailed, Reason: "stub_detected"})
	case hasDegraded(DegradedStubASTFallback):
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusPassed, Reason: DegradedStubASTFallback})
	default:
		checks = append(checks, CheckStatus{Name: dcverify.GateStubDetection, Status: CheckStatusPassed})
	}

	// 3. assert_free_test
	switch {
	case in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case in.State.Empty:
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotApplicable, Reason: "diff_empty"})
	case res.StubASTNotApplicable:
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotApplicable, Reason: "stub_ast_not_applicable"})
	case !hasGate(res.RigorApplied, dcverify.GateAssertFreeTest):
		reason := rigorReason
		if !res.RigorError {
			reason = "gate_not_reported"
		}
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusNotRun, Reason: reason})
	case hasGapType("assert_free_test"):
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusFailed, Reason: "assert_free_test"})
	case hasGapType("skipped_test"):
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusFailed, Reason: "skipped_test"})
	default:
		checks = append(checks, CheckStatus{Name: dcverify.GateAssertFreeTest, Status: CheckStatusPassed})
	}

	// 4. diff_coverage
	switch {
	case in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: dcverify.GateDiffCoverage, Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: dcverify.GateDiffCoverage, Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case !res.CoverageMeasured:
		reason := coverageSkippedReasonCode(res.CoverageSkippedReason, in.State.Empty, res.RigorError, rigorReason)
		checks = append(checks, CheckStatus{Name: dcverify.GateDiffCoverage, Status: CheckStatusNotRun, Reason: reason})
	case hasGapType("diff_not_exercised"):
		checks = append(checks, CheckStatus{Name: dcverify.GateDiffCoverage, Status: CheckStatusFailed, Reason: "diff_not_exercised"})
	default:
		checks = append(checks, CheckStatus{Name: dcverify.GateDiffCoverage, Status: CheckStatusPassed})
	}

	// 5. devmap_cone
	switch {
	case !devMapConeRan && in.DevMapCone == nil && in.DevMap == nil:
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusNotApplicable, Reason: "not_configured"})
	case !devMapConeRan && in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case !devMapConeRan && diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case !devMapConeRan:
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusNotApplicable, Reason: "not_configured"})
	case hasDegraded(DegradedDevMapConeIncomplete):
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusNotRun, Reason: DegradedDevMapConeIncomplete})
	case hasGapType("architecture_drift"):
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusFailed, Reason: "architecture_drift"})
	default:
		checks = append(checks, CheckStatus{Name: "devmap_cone", Status: CheckStatusPassed})
	}

	// 6. binary_secret_scan
	switch {
	case len(in.State.BinaryPaths) == 0:
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusNotApplicable, Reason: "no_binary_paths"})
	case in.Rigor == nil:
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusNotRun, Reason: RangeErrDCVerifyMissing})
	case diffSkippedTooLarge:
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusNotRun, Reason: DegradedDiffTooLarge})
	case res.RigorError:
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusNotRun, Reason: rigorReason})
	case hasDegraded(DegradedBinarySecretScanSkipped):
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusNotRun, Reason: DegradedBinarySecretScanSkipped})
	case hasBinarySecretGap():
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusFailed, Reason: "security_risk"})
	default:
		checks = append(checks, CheckStatus{Name: "binary_secret_scan", Status: CheckStatusPassed})
	}

	return SortCheckStatuses(checks)
}

func rangeRigorErrorReason(code string) string {
	switch code {
	case RangeErrInvalidMode, RangeErrGitError, RangeErrDirtyWorktree,
		RangeErrDCVerifyMissing, RangeErrDCVerifyFailed,
		RangeErrRequiredGatesAbsent, RangeErrEmptyDiffWithPaths:
		return code
	default:
		return RangeErrDCVerifyFailed
	}
}

func coverageSkippedReasonCode(raw string, diffEmpty, rigorError bool, rigorReason string) string {
	if rigorError {
		return rigorReason
	}
	if diffEmpty {
		return "no_diff"
	}
	lower := strings.ToLower(strings.TrimSpace(raw))
	switch {
	case strings.Contains(lower, "not supplied"):
		return "coverage_profile_not_supplied"
	case strings.Contains(lower, "disabled"):
		return "coverage_disabled"
	case strings.Contains(lower, "size limit"):
		return DegradedDiffTooLarge
	case strings.Contains(lower, "stale"):
		return "coverage_profile_stale"
	case strings.Contains(lower, "missing"), strings.Contains(lower, "not found"), strings.Contains(lower, "unreadable"):
		return "coverage_profile_missing"
	default:
		return DegradedCoverageNotMeasured
	}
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

func prioritizeBinaryPaths(in []string) []string {
	if len(in) == 0 {
		return []string{}
	}
	out := append([]string(nil), in...)
	sort.Slice(out, func(i, j int) bool {
		ci, cj := IsCodeOrPthPath(out[i]), IsCodeOrPthPath(out[j])
		if ci != cj {
			return ci
		}
		return out[i] < out[j]
	})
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
