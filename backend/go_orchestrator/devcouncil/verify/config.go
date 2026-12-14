package verify

import (
	"fmt"
	"os"
	"path/filepath"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
)

// DiffCoverageConfig controls diff∩coverage measurement and enforcement
// under `verification.diff_coverage.*` in `.devcouncil/config.yaml`.
type DiffCoverageConfig struct {
	Enforce    bool
	Measure    bool
	MeasureSet bool
	MinRatio   float64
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
	if parsed.RigorAcceptanceSamplesOnHardSet {
		cfg.Rigor.AcceptanceSamplesOnHard = parsed.RigorAcceptanceSamplesOnHard
	}
	if parsed.RigorExtraRepairAttemptsOnHardSet {
		cfg.Rigor.ExtraRepairAttemptsOnHard = parsed.RigorExtraRepairAttemptsOnHard
	}
	if parsed.RigorMinAddedLinesPerPlannedFileSet {
		cfg.Rigor.MinAddedLinesPerPlannedFile = parsed.RigorMinAddedLinesPerPlannedFile
	}

	if parsed.ExecutionCommandTimeoutSecondsSet {
		cfg.Execution.CommandTimeoutSeconds = parsed.ExecutionCommandTimeoutSeconds
	}

	return cfg
}
