package gatescfg

import (
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// EnvAllowKey is the config.yaml key that extends the verification command
// environment allowlist.
const EnvAllowKey = "verify.env_allow"

var allowedVerificationKeys = map[string]struct{}{
	"verification.diff_coverage.enforce":                  {},
	"verification.diff_coverage.measure":                  {},
	"verification.diff_coverage.min_ratio":                {},
	"verification.diff_coverage.command":                  {},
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

// inertExecutionKeys are legacy keys left in existing config.yaml files that
// are documented as inert and require no migration.
var inertExecutionKeys = map[string]struct{}{
	"execution.hook_gate.mode": {},
}

var retiredExecutionKeys = map[string]string{
	"execution.default_executor":              "unsupported in the Go host; remove this key from .devcouncil/config.yaml",
	"execution.enforce_file_scope_pre_verify": "retired; file scope is enforced by the Go write gate and verifier, remove this key from .devcouncil/config.yaml",
}

// ParsedVerificationLayer holds validated values parsed from the
// `verification.*` and `execution.*` sections of `.devcouncil/config.yaml`.
// Each *Set field reports whether the key was explicitly present in the file.
type ParsedVerificationLayer struct {
	DiffCoverageEnforce     bool
	DiffCoverageEnforceSet  bool
	DiffCoverageMeasure     bool
	DiffCoverageMeasureSet  bool
	DiffCoverageMinRatio    float64
	DiffCoverageMinRatioSet bool
	DiffCoverageCommand     string
	DiffCoverageCommandSet  bool
	// DiffCoverageProfilePath is a repository-relative coverage profile path
	// validated to stay inside the repository root.
	DiffCoverageProfilePath    string
	DiffCoverageProfilePathSet bool

	RigorEnabled                        bool
	RigorEnabledSet                     bool
	RigorCoarseAcceptanceProof          string
	RigorCoarseAcceptanceProofSet       bool
	RigorEffortHeuristics               string
	RigorEffortHeuristicsSet            bool
	RigorStubDetection                  string
	RigorStubDetectionSet               bool
	RigorEnforceCoverageOnHard          bool
	RigorEnforceCoverageOnHardSet       bool
	RigorReviewerRequiredOnHard         bool
	RigorReviewerRequiredOnHardSet      bool
	RigorAcceptanceSamplesOnHard        int
	RigorAcceptanceSamplesOnHardSet     bool
	RigorExtraRepairAttemptsOnHard      int
	RigorExtraRepairAttemptsOnHardSet   bool
	RigorMinAddedLinesPerPlannedFile    int
	RigorMinAddedLinesPerPlannedFileSet bool

	ExecutionCommandTimeoutSeconds    int
	ExecutionCommandTimeoutSecondsSet bool
}

// ValidateVerifyLayer strictly validates the `verify.*` section of a parsed
// `.devcouncil/config.yaml` layer.
func ValidateVerifyLayer(path string, layer flags.ConfigLayer) error {
	if _, scalar := layer.Values["verify"]; scalar {
		if line, ok := layer.Lines["verify"]; ok {
			return fmt.Errorf("%s:%d: verify must be a mapping, not a scalar or empty section", path, line)
		}
		return fmt.Errorf("%s: verify must be a mapping, not a scalar", path)
	}
	if line, listed := layer.Lists["verify"]; listed {
		return fmt.Errorf("%s:%d: verify must be a mapping, not a block list", path, line)
	}
	if line, listed := layer.Lists[EnvAllowKey]; listed {
		return fmt.Errorf("%s:%d: verify.env_allow must be written inline, as [NAME, NAME]; block lists are not read", path, line)
	}
	var unknown []string
	seenUnknown := map[string]struct{}{}
	recordUnknown := func(k string, line int) {
		if _, dup := seenUnknown[k]; dup {
			return
		}
		seenUnknown[k] = struct{}{}
		if line > 0 {
			unknown = append(unknown, fmt.Sprintf("%s (line %d)", k, line))
		} else {
			unknown = append(unknown, k)
		}
	}
	for k := range layer.Values {
		if strings.HasPrefix(k, "verify.") && k != EnvAllowKey {
			recordUnknown(k, layer.Lines[k])
		}
	}
	for k, line := range layer.Lines {
		if strings.HasPrefix(k, "verify.") && k != EnvAllowKey {
			recordUnknown(k, line)
		}
	}
	for k, line := range layer.Lists {
		if strings.HasPrefix(k, "verify.") && k != EnvAllowKey {
			recordUnknown(k, line)
		}
	}
	if len(unknown) > 0 {
		sort.Strings(unknown)
		return fmt.Errorf("%s: unknown verify config key(s): %s (allowed: %s)", path, strings.Join(unknown, ", "), EnvAllowKey)
	}
	return nil
}

// ParseVerificationLayer strictly validates and parses the `verification.*` and
// `execution.*` sections of a parsed `.devcouncil/config.yaml` layer.
//
// Any unknown key, retired execution key, block list, empty value, or
// out-of-range value under `verification.*` or `execution.*` returns an error
// carrying file path, key, and line number so callers fail closed. Foreign
// namespaces (`indexing.*`, `integrations.*`, `models.*`, `project.*`, etc.)
// are left untouched.
func ParseVerificationLayer(path string, layer flags.ConfigLayer) (ParsedVerificationLayer, error) {
	var out ParsedVerificationLayer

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
			if _, inert := inertExecutionKeys[k]; inert {
				return
			}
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
		return out, fmt.Errorf("%s: %s", path, strings.Join(errs, "; "))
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
		return out, err
	} else if ok {
		out.DiffCoverageEnforce = v
		out.DiffCoverageEnforceSet = true
	}
	if v, ok, err := parseBoolKey("verification.diff_coverage.measure"); err != nil {
		return out, err
	} else if ok {
		out.DiffCoverageMeasure = v
		out.DiffCoverageMeasureSet = true
	}
	if v, ok, err := parseRatioKey("verification.diff_coverage.min_ratio"); err != nil {
		return out, err
	} else if ok {
		out.DiffCoverageMinRatio = v
		out.DiffCoverageMinRatioSet = true
	}
	if raw, hasVal := layer.Values["verification.diff_coverage.command"]; hasVal || layer.Lines["verification.diff_coverage.command"] > 0 {
		line := layer.Lines["verification.diff_coverage.command"]
		val := strings.TrimSpace(raw)
		if val == "" {
			return out, fmt.Errorf("%s:%d: verification.diff_coverage.command must be a non-empty string", path, line)
		}
		out.DiffCoverageCommand = val
		out.DiffCoverageCommandSet = true
	}
	if raw, hasVal := layer.Values["verification.diff_coverage.profile_path"]; hasVal || layer.Lines["verification.diff_coverage.profile_path"] > 0 {
		line := layer.Lines["verification.diff_coverage.profile_path"]
		val := strings.TrimSpace(raw)
		if val == "" {
			return out, fmt.Errorf("%s:%d: verification.diff_coverage.profile_path must be a non-empty repository-relative path", path, line)
		}
		if err := safefile.ValidRepoPath(val); err != nil {
			return out, fmt.Errorf("%s:%d: verification.diff_coverage.profile_path must resolve inside the repository root: %v", path, line, err)
		}
		out.DiffCoverageProfilePath = val
		out.DiffCoverageProfilePathSet = true
	}

	if v, ok, err := parseBoolKey("verification.rigor.enabled"); err != nil {
		return out, err
	} else if ok {
		out.RigorEnabled = v
		out.RigorEnabledSet = true
	}
	if v, ok, err := parseModeKey("verification.rigor.coarse_acceptance_proof"); err != nil {
		return out, err
	} else if ok {
		out.RigorCoarseAcceptanceProof = v
		out.RigorCoarseAcceptanceProofSet = true
	}
	if v, ok, err := parseModeKey("verification.rigor.effort_heuristics"); err != nil {
		return out, err
	} else if ok {
		out.RigorEffortHeuristics = v
		out.RigorEffortHeuristicsSet = true
	}
	if v, ok, err := parseModeKey("verification.rigor.stub_detection"); err != nil {
		return out, err
	} else if ok {
		out.RigorStubDetection = v
		out.RigorStubDetectionSet = true
	}
	if v, ok, err := parseBoolKey("verification.rigor.enforce_coverage_on_hard"); err != nil {
		return out, err
	} else if ok {
		out.RigorEnforceCoverageOnHard = v
		out.RigorEnforceCoverageOnHardSet = true
	}
	if v, ok, err := parseBoolKey("verification.rigor.reviewer_required_on_hard"); err != nil {
		return out, err
	} else if ok {
		out.RigorReviewerRequiredOnHard = v
		out.RigorReviewerRequiredOnHardSet = true
	}
	if v, ok, err := parseIntKey("verification.rigor.acceptance_samples_on_hard", 0); err != nil {
		return out, err
	} else if ok {
		out.RigorAcceptanceSamplesOnHard = v
		out.RigorAcceptanceSamplesOnHardSet = true
	}
	if v, ok, err := parseIntKey("verification.rigor.extra_repair_attempts_on_hard", 0); err != nil {
		return out, err
	} else if ok {
		out.RigorExtraRepairAttemptsOnHard = v
		out.RigorExtraRepairAttemptsOnHardSet = true
	}
	if v, ok, err := parseIntKey("verification.rigor.min_added_lines_per_planned_file", 0); err != nil {
		return out, err
	} else if ok {
		out.RigorMinAddedLinesPerPlannedFile = v
		out.RigorMinAddedLinesPerPlannedFileSet = true
	}

	if v, ok, err := parseIntKey("execution.command_timeout", 1); err != nil {
		return out, err
	} else if ok {
		out.ExecutionCommandTimeoutSeconds = v
		out.ExecutionCommandTimeoutSecondsSet = true
	}

	if out.DiffCoverageMeasureSet && !out.DiffCoverageMeasure && (out.DiffCoverageEnforce || out.RigorEnforceCoverageOnHard) {
		line := layer.Lines["verification.diff_coverage.measure"]
		return out, fmt.Errorf("%s:%d: verification.diff_coverage.measure: false cannot be combined with coverage enforcement (verification.diff_coverage.enforce or verification.rigor.enforce_coverage_on_hard)", path, line)
	}
	if out.DiffCoverageCommandSet && !out.DiffCoverageProfilePathSet {
		line := layer.Lines["verification.diff_coverage.command"]
		return out, fmt.Errorf("%s:%d: verification.diff_coverage.command requires verification.diff_coverage.profile_path", path, line)
	}

	return out, nil
}
