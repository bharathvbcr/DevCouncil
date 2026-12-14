package verify

import (
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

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
	AcceptanceSamplesOnHard     int
	ExtraRepairAttemptsOnHard   int
	MinAddedLinesPerPlannedFile int
}

// IsEnabled reports whether rigor checks are enabled.
// Defaults to true when Enabled was not explicitly configured.
func (c RigorConfig) IsEnabled() bool {
	if !c.EnabledSet {
		return true
	}
	return c.Enabled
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
			StubDetection:               "hard",
			EnforceCoverageOnHard:       false,
			ReviewerRequiredOnHard:      false,
			AcceptanceSamplesOnHard:     2,
			ExtraRepairAttemptsOnHard:   1,
			MinAddedLinesPerPlannedFile: 5,
		},
		Execution: ExecutionConfig{
			CommandTimeoutSeconds: int(CommandTimeout / time.Second),
		},
	}
}

var allowedVerificationKeys = map[string]struct{}{
	"verification.diff_coverage.enforce":                  {},
	"verification.diff_coverage.measure":                  {},
	"verification.diff_coverage.min_ratio":                {},
	"verification.diff_coverage.profile_path":             {},
	"verification.rigor.enabled":                          {},
	"verification.rigor.coarse_acceptance_proof":          {},
	"verification.rigor.effort_heuristics":                {},
	"verification.rigor.stub_detection":                   {},
	"verification.rigor.enforce_coverage_on_hard":         {},
	"verification.rigor.reviewer_required_on_hard":        {},
	"verification.rigor.acceptance_samples_on_hard":       {},
	"verification.rigor.extra_repair_attempts_on_hard":    {},
	"verification.rigor.min_added_lines_per_planned_file": {},
}

var allowedExecutionKeys = map[string]struct{}{
	"execution.command_timeout": {},
}

var retiredExecutionKeys = map[string]string{
	"execution.default_executor":              "unsupported in the Go host; remove this key from .devcouncil/config.yaml",
	"execution.enforce_file_scope_pre_verify": "retired; file scope is enforced by the Go write gate and verifier, remove this key from .devcouncil/config.yaml",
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

	// Reject scalar/empty/list section headers and unknown or retired keys
	// under verification.* and execution.*.
	var errs []string
	seenErrKey := map[string]struct{}{}
	recordErr := func(key, msg string) {
		if _, dup := seenErrKey[key]; dup {
			return
		}
		seenErrKey[key] = struct{}{}
		errs = append(errs, msg)
	}
	formatKey := func(k string, line int) string {
		if line > 0 {
			return fmt.Sprintf("%s (line %d)", k, line)
		}
		return k
	}

	checkKey := func(k string, line int, isList bool) {
		switch {
		case k == "verification" || k == "verification.diff_coverage" || k == "verification.rigor":
			if isList {
				recordErr(k, fmt.Sprintf("%s must be a mapping, not a block list", formatKey(k, line)))
			} else {
				recordErr(k, fmt.Sprintf("%s must be a mapping, not a scalar or empty section", formatKey(k, line)))
			}
		case strings.HasPrefix(k, "verification."):
			if _, ok := allowedVerificationKeys[k]; !ok {
				recordErr(k, fmt.Sprintf("unknown verification config key %s", formatKey(k, line)))
			} else if isList {
				recordErr(k, fmt.Sprintf("%s must be a scalar, not a block list", formatKey(k, line)))
			}
		case k == "execution":
			if isList {
				recordErr(k, fmt.Sprintf("%s must be a mapping, not a block list", formatKey(k, line)))
			} else {
				recordErr(k, fmt.Sprintf("%s must be a mapping, not a scalar or empty section", formatKey(k, line)))
			}
		case strings.HasPrefix(k, "execution."):
			if why, retired := retiredExecutionKeys[k]; retired {
				recordErr(k, fmt.Sprintf("retired execution config key %s: %s", formatKey(k, line), why))
			} else if _, ok := allowedExecutionKeys[k]; !ok {
				recordErr(k, fmt.Sprintf("unknown execution config key %s", formatKey(k, line)))
			} else if isList {
				recordErr(k, fmt.Sprintf("%s must be a scalar, not a block list", formatKey(k, line)))
			}
		}
	}

	for k := range layer.Values {
		checkKey(k, layer.Lines[k], false)
	}
	for k, line := range layer.Lines {
		checkKey(k, line, false)
	}
	for k, line := range layer.Lists {
		checkKey(k, line, true)
	}
	if len(errs) > 0 {
		sort.Strings(errs)
		cfg.Err = fmt.Sprintf("%s: %s", path, strings.Join(errs, "; "))
		return cfg
	}

	parseBoolKey := func(key string) (val bool, present bool, err error) {
		raw, hasVal := layer.Values[key]
		line, hasLine := layer.Lines[key]
		if !hasVal && !hasLine {
			return false, false, nil
		}
		s := strings.TrimSpace(strings.ToLower(raw))
		switch s {
		case "true", "1", "yes", "on":
			return true, true, nil
		case "false", "0", "no", "off":
			return false, true, nil
		default:
			return false, true, fmt.Errorf("%s:%d: %s must be a boolean (got %q)", path, line, key, raw)
		}
	}

	parseModeKey := func(key string) (val string, present bool, err error) {
		raw, hasVal := layer.Values[key]
		line, hasLine := layer.Lines[key]
		if !hasVal && !hasLine {
			return "", false, nil
		}
		s := strings.TrimSpace(strings.ToLower(raw))
		switch s {
		case "off", "never", "hard", "always":
			return s, true, nil
		default:
			return "", true, fmt.Errorf("%s:%d: %s must be one of off, never, hard, always (got %q)", path, line, key, raw)
		}
	}

	parseIntKey := func(key string, min int) (val int, present bool, err error) {
		raw, hasVal := layer.Values[key]
		line, hasLine := layer.Lines[key]
		if !hasVal && !hasLine {
			return 0, false, nil
		}
		s := strings.TrimSpace(raw)
		n, convErr := strconv.Atoi(s)
		if convErr != nil || n < min {
			return 0, true, fmt.Errorf("%s:%d: %s must be an integer >= %d (got %q)", path, line, key, min, raw)
		}
		return n, true, nil
	}

	parseRatioKey := func(key string) (val float64, present bool, err error) {
		raw, hasVal := layer.Values[key]
		line, hasLine := layer.Lines[key]
		if !hasVal && !hasLine {
			return 0, false, nil
		}
		s := strings.TrimSpace(raw)
		f, convErr := strconv.ParseFloat(s, 64)
		if convErr != nil || math.IsNaN(f) || math.IsInf(f, 0) || f < 0.0 || f > 1.0 {
			return 0, true, fmt.Errorf("%s:%d: %s must be a number in [0.0, 1.0] (got %q)", path, line, key, raw)
		}
		return f, true, nil
	}

	if v, ok, err := parseBoolKey("verification.diff_coverage.enforce"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.DiffCoverage.Enforce = v
	}
	if v, ok, err := parseBoolKey("verification.diff_coverage.measure"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.DiffCoverage.Measure = v
		cfg.DiffCoverage.MeasureSet = true
	}
	if v, ok, err := parseRatioKey("verification.diff_coverage.min_ratio"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.DiffCoverage.MinRatio = v
	}
	if raw, hasVal := layer.Values["verification.diff_coverage.profile_path"]; hasVal || layer.Lines["verification.diff_coverage.profile_path"] > 0 {
		line := layer.Lines["verification.diff_coverage.profile_path"]
		val := strings.TrimSpace(raw)
		if val == "" {
			cfg.Err = fmt.Sprintf("%s:%d: verification.diff_coverage.profile_path must be a non-empty repository-relative path", path, line)
			return cfg
		}
		if err := safefile.ValidRepoPath(val); err != nil {
			cfg.Err = fmt.Sprintf("%s:%d: verification.diff_coverage.profile_path must resolve inside the repository root: %v", path, line, err)
			return cfg
		}
		cfg.DiffCoverage.ProfilePath = val
	}

	if v, ok, err := parseBoolKey("verification.rigor.enabled"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.Enabled = v
		cfg.Rigor.EnabledSet = true
	}
	if v, ok, err := parseModeKey("verification.rigor.coarse_acceptance_proof"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.CoarseAcceptanceProof = v
	}
	if v, ok, err := parseModeKey("verification.rigor.effort_heuristics"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.EffortHeuristics = v
	}
	if v, ok, err := parseModeKey("verification.rigor.stub_detection"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.StubDetection = v
	}
	if v, ok, err := parseBoolKey("verification.rigor.enforce_coverage_on_hard"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.EnforceCoverageOnHard = v
	}
	if v, ok, err := parseBoolKey("verification.rigor.reviewer_required_on_hard"); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.ReviewerRequiredOnHard = v
	}
	if v, ok, err := parseIntKey("verification.rigor.acceptance_samples_on_hard", 0); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.AcceptanceSamplesOnHard = v
	}
	if v, ok, err := parseIntKey("verification.rigor.extra_repair_attempts_on_hard", 0); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.ExtraRepairAttemptsOnHard = v
	}
	if v, ok, err := parseIntKey("verification.rigor.min_added_lines_per_planned_file", 0); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Rigor.MinAddedLinesPerPlannedFile = v
	}

	if v, ok, err := parseIntKey("execution.command_timeout", 1); err != nil {
		cfg.Err = err.Error()
		return cfg
	} else if ok {
		cfg.Execution.CommandTimeoutSeconds = v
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
