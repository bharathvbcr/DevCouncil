package verify

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// DiffCoverageConfig controls diff∩coverage measurement and enforcement
// under `verification.diff_coverage.*` in `.devcouncil/config.yaml`.
type DiffCoverageConfig struct {
	Enforce     bool
	Measure     bool
	MeasureSet  bool
	MinRatio    float64
	ProfilePath string
}

// ShouldMeasure reports whether diff coverage measurement is enabled.
// Defaults to true when Measure was not explicitly configured.
func (c DiffCoverageConfig) ShouldMeasure() bool {
	if !c.MeasureSet {
		return true
	}
	return c.Measure
}

// RigorConfig controls verification rigor settings under
// `verification.rigor.*` in `.devcouncil/config.yaml`.
type RigorConfig struct {
	Enabled                     bool
	EnabledSet                  bool
	CoarseAcceptanceProof       string
	EffortHeuristics            string
	StubDetection               string
	EnforceCoverageOnHard       bool
	ReviewerRequiredOnHard      bool
	MinAddedLinesPerPlannedFile int
}

// IsEnabled reports whether configurable rigor checks are enabled.
// Defaults to true when Enabled was not explicitly configured.
func (c RigorConfig) IsEnabled() bool {
	if !c.EnabledSet {
		return true
	}
	return c.Enabled
}

// rigorModeActive reports whether a rigor mode ("off", "never", "hard",
// "always") applies to the given task difficulty. An empty mode falls back to
// defaultWhenEmpty so zero-valued structs preserve caller compatibility.
func rigorModeActive(mode, difficulty string, defaultWhenEmpty bool) bool {
	switch strings.ToLower(strings.TrimSpace(mode)) {
	case "":
		return defaultWhenEmpty
	case "always":
		return true
	case "hard":
		return strings.EqualFold(strings.TrimSpace(difficulty), "hard")
	case "off", "never":
		return false
	default:
		return false
	}
}

// ExecutionConfig controls execution settings under `execution.*` in
// `.devcouncil/config.yaml`.
type ExecutionConfig struct {
	CommandTimeoutSeconds int
}

// CommandTimeoutDuration returns the configured per-command timeout, falling
// back to the package default CommandTimeout when unset.
func (c ExecutionConfig) CommandTimeoutDuration() time.Duration {
	if c.CommandTimeoutSeconds > 0 {
		return time.Duration(c.CommandTimeoutSeconds) * time.Second
	}
	return CommandTimeout
}

// VerificationConfig holds the validated `verification.*` and `execution.*`
// settings loaded from `.devcouncil/config.yaml`.
type VerificationConfig struct {
	DiffCoverage DiffCoverageConfig
	Rigor        RigorConfig
	Execution    ExecutionConfig
	ConfigPath   string
	Err          string
}

// DefaultVerificationConfig returns the backward-compatible default policy used
// when `.devcouncil/config.yaml` is absent or omits verification keys.
func DefaultVerificationConfig() VerificationConfig {
	return VerificationConfig{
		DiffCoverage: DiffCoverageConfig{
			Enforce:    false,
			Measure:    true,
			MeasureSet: true,
			MinRatio:   0.0,
		},
		Rigor: RigorConfig{
			Enabled:                     true,
			EnabledSet:                  true,
			CoarseAcceptanceProof:       "off",
			EffortHeuristics:            "off",
			StubDetection:               "always",
			EnforceCoverageOnHard:       false,
			ReviewerRequiredOnHard:      false,
			MinAddedLinesPerPlannedFile: 5,
		},
		Execution: ExecutionConfig{
			CommandTimeoutSeconds: int(CommandTimeout / time.Second),
		},
	}
}

// LoadVerificationConfig reads and strictly validates `verification.*` and
// `execution.*` from `<root>/.devcouncil/config.yaml`.
//
// A missing file returns DefaultVerificationConfig() with no error. Any unknown
// key, retired execution key, block list, empty value, or out-of-range value
// under `verification.*` or `execution.*` sets Err with file path, key, and
// line number so callers fail closed. Foreign namespaces (`indexing.*`,
// `integrations.*`, `models.*`, `project.*`, etc.) are left untouched.
func LoadVerificationConfig(root string) VerificationConfig {
	cfg := DefaultVerificationConfig()
	path := filepath.Join(root, ".devcouncil", "config.yaml")
	cfg.ConfigPath = path
	f, err := flags.OpenRegular(path)
	if err != nil {
		if os.IsNotExist(err) {
			return cfg
		}
		cfg.Err = fmt.Sprintf("%s: %v", path, err)
		return cfg
	}
	defer func() { _ = f.Close() }()

	layer, err := flags.ParseConfigLayer(f)
	if err != nil {
		cfg.Err = fmt.Sprintf("%s: %v", path, err)
		return cfg
	}

	parsed, err := gatescfg.ParseVerificationLayer(path, layer)
	if err != nil {
		cfg.Err = err.Error()
		return cfg
	}

	if parsed.DiffCoverageEnforceSet {
		cfg.DiffCoverage.Enforce = parsed.DiffCoverageEnforce
	}
	if parsed.DiffCoverageMeasureSet {
		cfg.DiffCoverage.Measure = parsed.DiffCoverageMeasure
		cfg.DiffCoverage.MeasureSet = true
	}
	if parsed.DiffCoverageMinRatioSet {
		cfg.DiffCoverage.MinRatio = parsed.DiffCoverageMinRatio
	}
	if parsed.DiffCoverageProfilePathSet {
		cfg.DiffCoverage.ProfilePath = parsed.DiffCoverageProfilePath
	}

	if parsed.RigorEnabledSet {
		cfg.Rigor.Enabled = parsed.RigorEnabled
		cfg.Rigor.EnabledSet = true
	}
	if parsed.RigorCoarseAcceptanceProofSet {
		cfg.Rigor.CoarseAcceptanceProof = parsed.RigorCoarseAcceptanceProof
	}
	if parsed.RigorEffortHeuristicsSet {
		cfg.Rigor.EffortHeuristics = parsed.RigorEffortHeuristics
	}
	if parsed.RigorStubDetectionSet {
		cfg.Rigor.StubDetection = parsed.RigorStubDetection
	}
	if parsed.RigorEnforceCoverageOnHardSet {
		cfg.Rigor.EnforceCoverageOnHard = parsed.RigorEnforceCoverageOnHard
	}
	if parsed.RigorReviewerRequiredOnHardSet {
		cfg.Rigor.ReviewerRequiredOnHard = parsed.RigorReviewerRequiredOnHard
	}
	if parsed.RigorMinAddedLinesPerPlannedFileSet {
		cfg.Rigor.MinAddedLinesPerPlannedFile = parsed.RigorMinAddedLinesPerPlannedFile
	}

	if parsed.ExecutionCommandTimeoutSecondsSet {
		cfg.Execution.CommandTimeoutSeconds = parsed.ExecutionCommandTimeoutSeconds
	}

	return cfg
}

// ResolveConfiguredCoveragePath validates and resolves a configured
// `verification.diff_coverage.profile_path` against root. It ensures the path
// stays inside the repository root without following symlinks and names an
// existing regular file. If the path is invalid, escapes root, is a symlink,
// or does not exist, ok is false and skipReason explains why.
func ResolveConfiguredCoveragePath(root, relPath string) (absPath string, skipReason string, ok bool) {
	rel := strings.TrimSpace(relPath)
	if root == "" || rel == "" {
		return "", "", false
	}
	if err := safefile.ValidRepoPath(rel); err != nil {
		return "", fmt.Sprintf("configured coverage profile %q is invalid: %v", rel, err), false
	}
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		resolvedRoot = filepath.Clean(root)
	}
	candidate := filepath.Join(resolvedRoot, filepath.FromSlash(rel))
	info, err := os.Lstat(candidate)
	if err != nil {
		if os.IsNotExist(err) {
			return "", fmt.Sprintf("configured coverage profile %q does not exist", rel), false
		}
		return "", fmt.Sprintf("configured coverage profile %q could not be inspected: %v", rel, err), false
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return "", fmt.Sprintf("configured coverage profile %q is a symlink (refused)", rel), false
	}
	if !info.Mode().IsRegular() {
		return "", fmt.Sprintf("configured coverage profile %q is not a regular file", rel), false
	}
	resolvedCandidate, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		return "", fmt.Sprintf("configured coverage profile %q could not be resolved: %v", rel, err), false
	}
	relToRoot, err := filepath.Rel(resolvedRoot, resolvedCandidate)
	if err != nil || relToRoot == ".." || strings.HasPrefix(relToRoot, ".."+string(os.PathSeparator)) {
		return "", fmt.Sprintf("configured coverage profile %q resolves outside the repository root", rel), false
	}
	return resolvedCandidate, "", true
}

// checkConfiguredCoverageFreshness rejects a configured profile_path when it is
// strictly older than the latest modification time of any changed working-tree
// file (excluding the profile itself).
func checkConfiguredCoverageFreshness(root, relPath, absPath string, changedFiles []string) (skipReason string, fresh bool) {
	profInfo, err := os.Lstat(absPath)
	if err != nil {
		return fmt.Sprintf("configured coverage profile %q could not be inspected: %v", relPath, err), false
	}
	profTime := profInfo.ModTime()
	cleanRel := filepath.ToSlash(filepath.Clean(relPath))
	for _, cf := range changedFiles {
		norm := filepath.ToSlash(filepath.Clean(cf))
		if norm == cleanRel {
			continue
		}
		full := filepath.Join(root, filepath.FromSlash(cf))
		info, err := os.Lstat(full)
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		if os.SameFile(profInfo, info) {
			continue
		}
		if profTime.Before(info.ModTime()) {
			return fmt.Sprintf("configured coverage profile %q is stale (older than working tree modification of %s)", relPath, cf), false
		}
	}
	return "", true
}

func sameFilePath(a, b string) bool {
	if a == "" || b == "" {
		return false
	}
	if filepath.Clean(a) == filepath.Clean(b) {
		return true
	}
	ra, errA := filepath.EvalSymlinks(a)
	rb, errB := filepath.EvalSymlinks(b)
	if errA == nil && errB == nil && ra == rb {
		return true
	}
	ia, errA := os.Lstat(a)
	ib, errB := os.Lstat(b)
	return errA == nil && errB == nil && os.SameFile(ia, ib)
}
