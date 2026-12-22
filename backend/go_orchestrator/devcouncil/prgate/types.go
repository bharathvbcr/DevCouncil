// Package prgate implements the pure, deterministic evaluation and rendering
// layer for `devcouncil pr-gate`.
//
// Security and privacy invariants:
//   - Outcomes are strictly `success`, `failure`, `error` (including degraded),
//     or `skipped` (mode=off, posts nothing). Degraded NEVER maps to `neutral`.
//   - Exit codes: 0 (pass/skipped), 1 (failure), 2 (error/degraded), 64 (usage).
//   - Markdown PR comments, SARIF message.text, and workflow annotations emit
//     ONLY fixed per-gate vocabulary, counts, and escaped repository paths —
//     never symbol names, owner emails, Gap.Description, Gap.Evidence,
//     Gap.RecommendedFix, or subprocess stderr.
//   - Output is deterministic: no timestamps, sorted lists, hard caps on
//     annotations (<= 50) and comment length (< 65,536 bytes).
package prgate

import (
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

const (
	// SchemaVersion is the JSON schema identifier for `devcouncil pr-gate`.
	SchemaVersion = "devcouncil.pr_gate/v1"

	// StatusContext is the dedicated GitHub commit status context for PR Gate.
	// Distinct from GitPulse's `devcouncil/verify` so they never overwrite each other.
	StatusContext = "devcouncil/pr-gate"

	// StickyMarker is the hidden HTML marker identifying the PR Gate sticky comment.
	// Callers must match BOTH this marker AND the bot author when updating comments.
	StickyMarker = "<!-- devcouncil:pr-gate -->"

	OutcomeSuccess = "success"
	OutcomeFailure = "failure"
	OutcomeError   = "error"
	OutcomeSkipped = "skipped"

	ExitPass  = 0
	ExitFail  = 1
	ExitError = 2
	ExitUsage = 64

	MaxAnnotations       = 50
	MaxCommentBytes      = 65000 // strictly below GitHub's 65,536-char comment limit
	MaxStatusDescription = 140   // GitHub commit status description limit
	MaxEvidenceBytes     = 256
	MaxMarkdownRows      = 100

	// MaxBlastDetailItems caps each blast detail list in the JSON report, and
	// MaxBlastDetailRows caps each blast detail table in the PR comment.
	MaxBlastDetailItems = 100
	MaxBlastDetailRows  = 20

	BlastCompletenessTierDefault = "tiered"
	BlastCompletenessTierStrict  = "strict_unattributed"

	FullSuiteFallbackNone     = "none"
	FullSuiteFallbackVerified = "verified"
	FullSuiteFallbackApplied  = "applied"
)

// PreviewCheckResult holds the outcome of running `devmap preview` on one
// changed source file in the PR range.
type PreviewCheckResult struct {
	Path    string
	Report  *devmap.PreviewReport
	Err     error
	Skipped bool
}

// EvalInput holds the pre-collected verification and blast inputs for Evaluate.
type EvalInput struct {
	Mode                string
	BaseSHA             string
	HeadSHA             string
	MergeBaseSHA        string
	Range               verify.RangeResult
	Blast               *devmap.Blast
	BlastErr            error
	Previews            []PreviewCheckResult
	PreviewsErr         error
	PreviewSkippedCount int
	ShapeCheck          *devmap.ShapeCheckReport
	ShapeCheckErr       error
	DiffCheck           *devmap.DiffCheck
	DiffCheckErr        error
	Breaking            *devmap.BreakingCheckReport
	BreakingErr         error
	// RepoMap provides optional authoritative DevMap subsystem and layer
	// ownership for BlastQualification. When nil, QualifyBlast derives
	// deterministic directory-based subsystem and layer summaries.
	RepoMap        *repomap.Map
	Diagnostics    *devmap.Diagnostics
	DiagnosticsErr error
	// StructuralGaps and Structural carry optional advisory DevMap structural
	// diagnostics from the Go multi-query adapter.
	StructuralGaps []verify.Gap
	Structural     *verify.StructuralReport
	// AccessProvenance holds optional advisory access-provenance counts from
	// the isolated CLI adapter. Nil when not collected.
	AccessProvenance *AccessProvenanceSummary
	// Collisions holds optional cross-branch symbol collision results from refs/notes/waylode-claims.
	Collisions *CollisionCheckResult
	// CheckoutMismatch is true when the checked-out HEAD does not equal HeadSHA.
	CheckoutMismatch bool
	// StrictUnattributed promotes `outside_every_symbol` blast signals from
	// advisory notices to hard degraded checks.
	StrictUnattributed bool
	// FullSuiteVerifiedSHA is the trusted 40-hex commit SHA verified by a CI
	// full test suite fallback run. It must equal HeadSHA to resolve hard blast
	// completeness gaps (`impact_incomplete`, `affected_tests_incomplete`,
	// `no_post_image_lines`).
	FullSuiteVerifiedSHA string
	// MergeTree holds optional 1-by-N target-vs-sibling `git merge-tree`
	// results when `--merge-tree` is enabled.
	MergeTree *MergeTreeSummary
	// MergeQueuePlan holds an optional `devmap merge-queue-plan` report when
	// `--merge-queue` is enabled.
	MergeQueuePlan *devmap.MergeQueuePlanReport
	// MergeQueueLabels maps commit SHAs in MergeQueuePlan to human-readable refs.
	MergeQueueLabels map[string]string
	// MergeQueueErr records a runner-level error when `--merge-queue` could not execute.
	MergeQueueErr error
	// MergeQueueExternalScope documents the scope of external conflicts fed into
	// MergeQueuePlan (e.g. "target_vs_siblings" for 1-by-N checks).
	MergeQueueExternalScope string
	// SARIFInputs holds the external SARIF 2.1.0 reports loaded for
	// `--sarif-input`, including the error of each one that could not be used.
	SARIFInputs []SARIFInputResult
}

// MergeTreeSiblingResult records the 3-way `git merge-tree` result against one sibling ref.
type MergeTreeSiblingResult struct {
	Ref           string   `json:"ref"`
	HeadSHA       string   `json:"head_sha,omitempty"`
	HasConflict   bool     `json:"has_conflict"`
	ConflictPaths []string `json:"conflict_paths,omitempty"`
	Error         string   `json:"error,omitempty"`
}

// MergeTreeSummary summarizes opt-in 1-by-N target-vs-sibling `git merge-tree` checks.
type MergeTreeSummary struct {
	Scope           string                   `json:"scope"`
	SiblingsChecked int                      `json:"siblings_checked"`
	ConflictCount   int                      `json:"conflict_count"`
	Results         []MergeTreeSiblingResult `json:"results,omitempty"`
}

// BreakingQualification summarizes structured breaking-change results from
// `dc-breaking-check` in a privacy-safe form (counts and verdict only).
type BreakingQualification struct {
	Available                    bool   `json:"available"`
	Schema                       string `json:"schema,omitempty"`
	Verdict                      string `json:"verdict,omitempty"`
	BlockingCount                int    `json:"blocking_count"`
	AdvisoryCount                int    `json:"advisory_count"`
	BrokenCallersCount           int    `json:"broken_callers_count"`
	TransitiveBrokenCallersCount int    `json:"transitive_broken_callers_count"`
	UpdatedCallersCount          int    `json:"updated_callers_count"`
	RouteMismatchesCount         int    `json:"route_mismatches_count"`
	RangeCacheHit                bool   `json:"range_cache_hit,omitempty"`
	FileCacheHits                int    `json:"file_cache_hits,omitempty"`
	FileCacheMisses              int    `json:"file_cache_misses,omitempty"`
	Error                        bool   `json:"error,omitempty"`
	ErrorCode                    string `json:"error_code,omitempty"`
}

// DiffCheckQualification summarizes the DevMap range breaking-change check.
type DiffCheckQualification struct {
	Available     bool   `json:"available"`
	Complete      bool   `json:"complete"`
	HeadSHA       string `json:"head_sha,omitempty"`
	Error         bool   `json:"error,omitempty"`
	ErrorCode     string `json:"error_code,omitempty"`
	FilesChecked  int    `json:"files_checked"`
	FindingsCount int    `json:"findings_count"`
}

// SubsystemBlast summarizes blast counts attributed to one DevMap subsystem
// and its architectural layer.
type SubsystemBlast struct {
	Subsystem    string `json:"subsystem"`
	Layer        string `json:"layer,omitempty"`
	ChangedFiles int    `json:"changed_files"`
	Seeds        int    `json:"seeds"`
	Impacted     int    `json:"impacted"`
}

// StructuralSummary is the privacy-safe JSON sidecar summary block for DevMap
// structural diagnostics in `devcouncil.pr_gate/v1`.
type StructuralSummary struct {
	Available        bool     `json:"available"`
	Degraded         bool     `json:"degraded"`
	GenerationID     int      `json:"generation_id,omitempty"`
	UnwiredFiles     int      `json:"unwired_files"`
	DeadSymbols      int      `json:"dead_symbols"`
	StrandedClusters int      `json:"stranded_clusters"`
	DuplicateGroups  int      `json:"duplicate_groups"`
	StructuralBloat  int      `json:"structural_bloat"`
	DegradedCodes    []string `json:"degraded_codes,omitempty"`
}

// BlastModuleItem is one impacted directory ("." for the repository root) and
// whether the tests that reach it moved with the change. TestSignal is one of
// the devmap.BlastTestSignal constants.
type BlastModuleItem struct {
	Path            string `json:"path"`
	Files           int    `json:"files"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
	TestSignal      string `json:"test_signal"`
}

// BlastFileItem is one impacted file.
type BlastFileItem struct {
	Path            string `json:"path"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
}

// BlastTestItem is one affected test file and its shortest hop distance from a
// changed symbol.
type BlastTestItem struct {
	Path     string `json:"path"`
	Distance int    `json:"distance"`
}

// BlastQualification is the qualified blast summary and its completeness signals.
//
// AffectedTestDetails, ImpactedModules and ImpactedFiles are nearest first and
// capped at MaxBlastDetailItems. Their uncapped totals are len(AffectedTests),
// ImpactedModulesCount and ImpactedFilesCount. ModuleTestSignals counts every
// impacted module by TestSignal, also uncapped.
type BlastQualification struct {
	Available            bool                               `json:"available"`
	Complete             bool                               `json:"complete"`
	CompletenessTier     string                             `json:"completeness_tier,omitempty"`
	FullSuiteVerified    bool                               `json:"full_suite_verified,omitempty"`
	FullSuiteFallback    string                             `json:"full_suite_fallback,omitempty"`
	FallbackResolved     int                                `json:"fallback_resolved,omitempty"`
	HeadSHA              string                             `json:"head_sha,omitempty"`
	Error                bool                               `json:"error,omitempty"`
	ErrorCode            string                             `json:"error_code,omitempty"`
	ChangedFilesCount    int                                `json:"changed_files_count"`
	SeedsCount           int                                `json:"seeds_count"`
	ImpactedCount        int                                `json:"impacted_count"`
	AffectedTests        []string                           `json:"affected_tests"`
	AffectedTestDetails  []BlastTestItem                    `json:"affected_test_details,omitempty"`
	ImpactedModules      []BlastModuleItem                  `json:"impacted_modules,omitempty"`
	ImpactedModulesCount int                                `json:"impacted_modules_count,omitempty"`
	ModuleTestSignals    map[string]int                     `json:"module_test_signals,omitempty"`
	ImpactedFiles        []BlastFileItem                    `json:"impacted_files,omitempty"`
	ImpactedFilesCount   int                                `json:"impacted_files_count,omitempty"`
	AffectedSubsystems   []SubsystemBlast                   `json:"affected_subsystems,omitempty"`
	AffectedLayers       []string                           `json:"affected_layers,omitempty"`
	UnattributedCount    int                                `json:"unattributed_count"`
	CompletenessEnvelope *devmap.DevMapCompletenessEnvelope `json:"completeness_envelope,omitempty"`
	Degraded             []DegradedItem                     `json:"degraded"`
	Notices              []NoticeItem                       `json:"notices"`
}

// FindingItem is one privacy-safe finding in the PR Gate report.
type FindingItem struct {
	ID      string `json:"id"`
	GapType string `json:"gap_type"`
	// Tool and RuleID name the external analyzer and its rule. They are set only
	// on findings ingested from SARIF.
	Tool             string `json:"tool,omitempty"`
	RuleID           string `json:"rule_id,omitempty"`
	Severity         string `json:"severity"`
	Blocking         bool   `json:"blocking"`
	HardSafety       bool   `json:"hard_safety"`
	Path             string `json:"path,omitempty"`
	Line             int    `json:"line,omitempty"`
	Message          string `json:"message"`
	EvidenceRedacted string `json:"evidence_redacted,omitempty"`
}

// StubAllowedItem records an author-controlled `allow-stub:` marker.
type StubAllowedItem struct {
	Path string `json:"path,omitempty"`
	Line int    `json:"line,omitempty"`
}

// DegradedItem is one structured reason the PR Gate could not verify completely.
type DegradedItem struct {
	Code    string `json:"code"`
	Path    string `json:"path,omitempty"`
	Message string `json:"message"`
}

// NoticeItem is one non-degrading informational notice (e.g. blast depth cap,
// outside_every_symbol ranges, dependency manifests, or language N/A).
type NoticeItem struct {
	Code    string `json:"code"`
	Path    string `json:"path,omitempty"`
	Message string `json:"message"`
}

// CoverageSummary summarizes diff coverage status (never measured as pass when absent).
type CoverageSummary struct {
	Measured bool   `json:"measured"`
	Status   string `json:"status"`
}

// SummaryCounts holds aggregate counts rendered in JSON, Markdown, and status descriptions.
type SummaryCounts struct {
	ChangedFiles            int `json:"changed_files"`
	BlockingFindings        int `json:"blocking_findings"`
	AdvisoryFindings        int `json:"advisory_findings"`
	HardSafety              int `json:"hard_safety"`
	StubAllowed             int `json:"stub_allowed"`
	Degraded                int `json:"degraded"`
	Notices                 int `json:"notices"`
	SensitivePaths          int `json:"sensitive_paths"`
	DependencyPaths         int `json:"dependency_paths"`
	AffectedTests           int `json:"affected_tests"`
	BreakingBlocking        int `json:"breaking_blocking,omitempty"`
	BreakingBrokenCallers   int `json:"breaking_broken_callers,omitempty"`
	BreakingUpdatedCallers  int `json:"breaking_updated_callers,omitempty"`
	BreakingRouteMismatches int `json:"breaking_route_mismatches,omitempty"`
	MutatingSeeds           int `json:"mutating_seeds,omitempty"`
	ReadOnlySeeds           int `json:"readonly_seeds,omitempty"`
	UnrecordedSites         int `json:"unrecorded_sites,omitempty"`
}

// CheckStatus aliases verify.CheckStatus so PR gate reports emit the same
// deterministic, privacy-safe per-check status records as range verification.
type CheckStatus = verify.CheckStatus

// Report is the canonical `devcouncil.pr_gate/v1` deterministic JSON payload.
type Report struct {
	Schema                  string                       `json:"schema"`
	Outcome                 string                       `json:"outcome"`
	ExitCode                int                          `json:"exit_code"`
	ShouldPost              bool                         `json:"should_post"`
	StatusContext           string                       `json:"status_context"`
	StatusState             string                       `json:"status_state,omitempty"`
	StatusDescription       string                       `json:"status_description,omitempty"`
	Mode                    string                       `json:"mode"`
	BaseSHA                 string                       `json:"base_sha,omitempty"`
	HeadSHA                 string                       `json:"head_sha,omitempty"`
	MergeBaseSHA            string                       `json:"merge_base_sha,omitempty"`
	ErrorCode               string                       `json:"error_code,omitempty"`
	BlastCompletenessTier   string                       `json:"blast_completeness_tier,omitempty"`
	FullSuiteVerified       bool                         `json:"full_suite_verified,omitempty"`
	FullSuiteFallback       string                       `json:"full_suite_fallback,omitempty"`
	Summary                 SummaryCounts                `json:"summary"`
	GatesRun                []string                     `json:"gates_run"`
	Checks                  []CheckStatus                `json:"checks"`
	Coverage                CoverageSummary              `json:"coverage"`
	Blast                   BlastQualification           `json:"blast"`
	Breaking                *BreakingQualification       `json:"breaking,omitempty"`
	DiffCheck               *DiffCheckQualification      `json:"diff_check,omitempty"`
	Structural              *StructuralSummary           `json:"structural,omitempty"`
	MergeTree               *MergeTreeSummary            `json:"merge_tree,omitempty"`
	MergeQueuePlan          *devmap.MergeQueuePlanReport `json:"merge_queue_plan,omitempty"`
	MergeQueueLabels        map[string]string            `json:"merge_queue_labels,omitempty"`
	MergeQueueExternalScope string                       `json:"merge_queue_external_scope,omitempty"`
	Findings                []FindingItem                `json:"findings"`
	StubAllowed             []StubAllowedItem            `json:"stub_allowed"`
	Degraded                []DegradedItem               `json:"degraded"`
	Notices                 []NoticeItem                 `json:"notices"`
	SensitivePaths          []string                     `json:"sensitive_paths"`
	DependencyPaths         []string                     `json:"dependency_paths"`
	UnscannedPaths          []string                     `json:"unscanned_paths,omitempty"`
}
