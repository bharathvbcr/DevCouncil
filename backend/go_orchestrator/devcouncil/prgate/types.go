// Package prgate implements the pure, deterministic evaluation and rendering
// layer for `devcouncil pr-gate`.
//
// Security and privacy invariants:
//   - Outcomes are strictly `success`, `failure`, `error` (including degraded),
//     or `skipped` (mode=off, posts nothing). Degraded NEVER maps to `neutral`.
//   - Exit codes: 0 (pass/skipped), 1 (failure), 2 (error/degraded), 64 (usage).
//   - Markdown PR comments, SARIF message.text, and workflow annotations emit
//     ONLY fixed per-gate vocabulary, counts, and escaped repository paths in
//     default `paths` blast-detail mode — never owner emails, Gap.Description,
//     Gap.Evidence, Gap.RecommendedFix, or subprocess stderr. Escaped symbol
//     names are emitted only when `--blast-detail=symbols` is explicitly set.
//   - Output is deterministic: no timestamps, sorted lists, hard caps on
//     annotations (<= 50) and comment length (< 65,536 bytes).
package prgate

import (
	"time"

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

	// BlastDetailPaths withholds symbol names and aggregates graph intelligence
	// to file/module paths and counts only (safe default for public forks).
	BlastDetailPaths = "paths"
	// BlastDetailSymbols opts into rendering symbol names in blast and graph
	// enrichment outputs.
	BlastDetailSymbols = "symbols"

	MaxEnrichNeighborTargets  = 16
	MaxEnrichFiles            = 20
	MaxEnrichTableRows        = 25
	DefaultGraphBudget        = 2000
	DefaultGraphEnrichTimeout = 30 * time.Second

	// Per-section caps for deterministic, bounded blast-radius summaries.
	MaxBlastModules = 25
	MaxBlastFiles   = 30
	MaxBlastTests   = 30
	MaxBlastSymbols = 25

	// Blast completeness policy tiers and full-suite fallback states.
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
	Mode            string
	BaseSHA         string
	HeadSHA         string
	MergeBaseSHA    string
	LastReviewedSHA string
	DiffBaseSHA     string
	AnalysisMode    string
	FallbackReason  string
	Range           verify.RangeResult
	Blast           *devmap.Blast
	BlastErr        error
	DiffCheck       *devmap.DiffCheck
	DiffCheckErr    error
	// Previews, PreviewSkippedCount, ShapeCheck and ShapeCheckErr carry the
	// per-file preview and API shape-check breaking-change pass.
	Previews            []PreviewCheckResult
	PreviewSkippedCount int
	ShapeCheck          *devmap.ShapeCheckReport
	ShapeCheckErr       error
	Breaking            *devmap.BreakingCheckReport
	BreakingErr         error
	// RepoMap provides optional authoritative DevMap subsystem and layer
	// ownership for BlastQualification. When nil, QualifyBlast derives
	// deterministic directory-based subsystem and layer summaries.
	RepoMap        *repomap.Map
	Diagnostics    *devmap.Diagnostics
	DiagnosticsErr error
	// DiagnosticsScope, when non-nil, is the path scope the structural
	// diagnostics are evaluated against in place of Range.ChangedFiles. An
	// incremental run sets it to the merge-base changed paths, so a finding
	// in a file only an earlier, already-reviewed push touched is still
	// reported.
	DiagnosticsScope []string
	// StructuralGaps and Structural carry optional advisory DevMap structural
	// diagnostics from the Go multi-query adapter.
	StructuralGaps []verify.Gap
	Structural     *verify.StructuralReport
	// AccessProvenance holds optional advisory access-provenance counts from
	// the isolated CLI adapter. Nil when not collected.
	AccessProvenance *AccessProvenanceSummary
	// BlastDetail controls whether symbol names are included ("symbols") or
	// withheld to file/module granularity ("paths", default).
	BlastDetail string
	// Enrichment holds optional bounded DevMap graph enrichment results.
	Enrichment *GraphEnrichment
	// Collisions holds optional cross-branch symbol collision results from refs/notes/waylode-claims.
	Collisions *CollisionCheckResult
	// CheckoutMismatch is true when the checked-out HEAD does not equal HeadSHA.
	CheckoutMismatch bool
	// AllowIncompleteBlast is a trusted policy override (never read from the PR
	// tree) that downgrades the four blast completeness gaps to Notices and
	// allows OutcomeSuccess when blast.Complete is false and no other blocking
	// or degraded checks exist.
	AllowIncompleteBlast bool
	// Attestation is the commit-bound Go test attestation for HeadSHA.
	Attestation *verify.TestAttestation
	// AttestationErr records any read/decode error when loading the attestation file.
	AttestationErr error
	// StrictUnattributed makes `outside_every_symbol` blast signals hard
	// degraded checks that neither AllowIncompleteBlast nor the full-suite
	// fallback resolves.
	StrictUnattributed bool
	// FullSuiteVerifiedSHA is the trusted 40-hex commit SHA verified by a CI
	// full test suite fallback run. It must equal HeadSHA to resolve hard blast
	// completeness gaps (`impact_incomplete`, `affected_tests_incomplete`,
	// `no_post_image_lines`, and non-strict `outside_every_symbol`). It never
	// resolves a truncated answer, other degraded checks, or the test
	// attestation requirement.
	FullSuiteVerifiedSHA string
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

// BlastModuleItem is one impacted directory/module in the PR Gate blast summary.
type BlastModuleItem struct {
	Path            string `json:"path"`
	Files           int    `json:"files"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
	TestSignal      string `json:"test_signal"`
}

// BlastFileItem is one impacted file in the PR Gate blast summary.
type BlastFileItem struct {
	Path            string `json:"path"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
}

// BlastTestItem is one affected test file with its shortest hop distance from a seed.
type BlastTestItem struct {
	Path     string `json:"path"`
	Distance int    `json:"distance"`
}

// BlastSeedItem is one changed seed symbol (emitted only when BlastDetail == "symbols").
type BlastSeedItem struct {
	QualifiedName string `json:"qualified_name"`
	FilePath      string `json:"file_path"`
	StartLine     int    `json:"start_line"`
	EndLine       int    `json:"end_line"`
	ChangedLines  int    `json:"changed_lines"`
	DeletionOnly  bool   `json:"deletion_only,omitempty"`
}

// BlastImpactedSymbolItem is one impacted caller symbol (emitted only when BlastDetail == "symbols").
type BlastImpactedSymbolItem struct {
	QualifiedName string `json:"qualified_name"`
	FilePath      string `json:"file_path"`
	Distance      int    `json:"distance"`
}

// BlastQualification is the qualified blast summary and its completeness signals.
type BlastQualification struct {
	Available            bool                      `json:"available"`
	Complete             bool                      `json:"complete"`
	CompletenessTier     string                    `json:"completeness_tier,omitempty"`
	FullSuiteVerified    bool                      `json:"full_suite_verified,omitempty"`
	FullSuiteFallback    string                    `json:"full_suite_fallback,omitempty"`
	FallbackResolved     int                       `json:"fallback_resolved,omitempty"`
	Detail               string                    `json:"detail,omitempty"`
	HeadSHA              string                    `json:"head_sha,omitempty"`
	Error                bool                      `json:"error,omitempty"`
	ErrorCode            string                    `json:"error_code,omitempty"`
	ChangedFilesCount    int                       `json:"changed_files_count"`
	SeedsCount           int                       `json:"seeds_count"`
	ImpactedCount        int                       `json:"impacted_count"`
	ImpactedFilesCount   int                       `json:"impacted_files_count,omitempty"`
	ImpactedModulesCount int                       `json:"impacted_modules_count,omitempty"`
	OwnerCount           int                       `json:"owner_count,omitempty"`
	AffectedTests        []string                  `json:"affected_tests"`
	AffectedTestDetails  []BlastTestItem           `json:"affected_test_details,omitempty"`
	ImpactedModules      []BlastModuleItem         `json:"impacted_modules,omitempty"`
	ImpactedFiles        []BlastFileItem           `json:"impacted_files,omitempty"`
	Seeds                []BlastSeedItem           `json:"seeds,omitempty"`
	ImpactedSymbols      []BlastImpactedSymbolItem `json:"impacted_symbols,omitempty"`
	UnattributedCount    int                       `json:"unattributed_count"`
	Degraded             []DegradedItem            `json:"degraded"`
	Notices              []NoticeItem              `json:"notices"`
	ChangedLinesTotal    int                       `json:"changed_lines_total,omitempty"`
	DeletionOnlySeeds    int                       `json:"deletion_only_seeds,omitempty"`
	AffectedSubsystems   []SubsystemBlast          `json:"affected_subsystems,omitempty"`
	AffectedLayers       []string                  `json:"affected_layers,omitempty"`

	// allAffectedTests is every distinct raw (unredacted) affected-test path,
	// sorted. Attestation coverage is checked against it; AffectedTests is the
	// redacted, display-capped copy rendered in the report.
	allAffectedTests []string
}

// GraphBrokenCaller records a caller affected by a removed or signature-changed
// symbol from `devmap preview`. In `paths` mode, symbol names are omitted and
// entries are aggregated per (CallerFile, TargetFile) pair.
type GraphBrokenCaller struct {
	CallerFile   string  `json:"caller_file"`
	CallerSymbol string  `json:"caller_symbol,omitempty"`
	TargetFile   string  `json:"target_file"`
	TargetSymbol string  `json:"target_symbol,omitempty"`
	Confidence   float64 `json:"confidence,omitempty"`
	Count        int     `json:"count"`
}

// GraphNeighborSummary summarizes 1-hop inbound/outbound call-graph neighbors.
// In `paths` mode, Target is omitted and entries are aggregated per FilePath.
type GraphNeighborSummary struct {
	FilePath     string `json:"file_path"`
	Target       string `json:"target,omitempty"`
	CallersCount int    `json:"callers_count"`
	CalleesCount int    `json:"callees_count"`
	HiddenEdges  int    `json:"hidden_edges,omitempty"`
}

// GraphModuleEdge summarizes outbound cross-module dependency edges from `deps`.
type GraphModuleEdge struct {
	SourceModule string `json:"source_module"`
	TargetModule string `json:"target_module"`
	EdgeCount    int    `json:"edge_count"`
}

// GraphDeadSymbol records newly unreachable symbols strictly inside changed
// files. In `paths` mode, Symbol is omitted and entries are aggregated per file.
type GraphDeadSymbol struct {
	FilePath    string  `json:"file_path"`
	Symbol      string  `json:"symbol,omitempty"`
	Confidence  float64 `json:"confidence,omitempty"`
	IsExempt    bool    `json:"is_exempt,omitempty"`
	Count       int     `json:"count"`
	ExemptCount int     `json:"exempt_count,omitempty"`
}

// GraphEnrichment holds bounded, non-degrading call-graph diff signals from
// warm DevMap `neighbors`, `deps`, `dead`, and `preview` queries.
type GraphEnrichment struct {
	Enabled                bool                   `json:"enabled"`
	Detail                 string                 `json:"detail"`
	NeighborTargetsQueried int                    `json:"neighbor_targets_queried"`
	DepsFilesAnalyzed      int                    `json:"deps_files_analyzed"`
	PreviewFilesAnalyzed   int                    `json:"preview_files_analyzed"`
	Truncated              bool                   `json:"truncated,omitempty"`
	BrokenCallers          []GraphBrokenCaller    `json:"broken_callers"`
	Neighbors              []GraphNeighborSummary `json:"neighbors"`
	CrossModuleDeps        []GraphModuleEdge      `json:"cross_module_deps"`
	DeadSymbols            []GraphDeadSymbol      `json:"dead_symbols"`
	Notices                []NoticeItem           `json:"notices"`
}

// FindingItem is one privacy-safe finding in the PR Gate report.
type FindingItem struct {
	ID               string `json:"id"`
	GapType          string `json:"gap_type"`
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

// NoticeItem is one non-degrading informational notice (e.g. owners_unavailable,
// waived blast completeness gaps, dependency manifests, or language N/A).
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

// TestAttestationSummary summarizes commit-bound affected-test attestation
// coverage using only fixed vocabulary, counts, and redacted repo paths.
type TestAttestationSummary struct {
	Provided     bool     `json:"provided"`
	Valid        bool     `json:"valid"`
	HeadSHA      string   `json:"head_sha,omitempty"`
	ErrorCode    string   `json:"error_code,omitempty"`
	CoveredCount int      `json:"covered_count"`
	PassedCount  int      `json:"passed_count"`
	FailedCount  int      `json:"failed_count"`
	MissingCount int      `json:"missing_count"`
	FailedTests  []string `json:"failed_tests"`
	MissingTests []string `json:"missing_tests"`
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
	AffectedTestsCovered    int `json:"affected_tests_covered"`
	AffectedTestsMissing    int `json:"affected_tests_missing"`
	AffectedTestsFailed     int `json:"affected_tests_failed"`
	BreakingBlocking        int `json:"breaking_blocking,omitempty"`
	BreakingBrokenCallers   int `json:"breaking_broken_callers,omitempty"`
	BreakingUpdatedCallers  int `json:"breaking_updated_callers,omitempty"`
	BreakingRouteMismatches int `json:"breaking_route_mismatches,omitempty"`
	MutatingSeeds           int `json:"mutating_seeds,omitempty"`
	ReadOnlySeeds           int `json:"readonly_seeds,omitempty"`
	UnrecordedSites         int `json:"unrecorded_sites,omitempty"`
}

// Report is the canonical `devcouncil.pr_gate/v1` deterministic JSON payload.
type Report struct {
	Schema                string                  `json:"schema"`
	Outcome               string                  `json:"outcome"`
	ExitCode              int                     `json:"exit_code"`
	ShouldPost            bool                    `json:"should_post"`
	StatusContext         string                  `json:"status_context"`
	StatusState           string                  `json:"status_state,omitempty"`
	StatusDescription     string                  `json:"status_description,omitempty"`
	Mode                  string                  `json:"mode"`
	AllowIncompleteBlast  bool                    `json:"allow_incomplete_blast,omitempty"`
	BaseSHA               string                  `json:"base_sha,omitempty"`
	HeadSHA               string                  `json:"head_sha,omitempty"`
	MergeBaseSHA          string                  `json:"merge_base_sha,omitempty"`
	LastReviewedSHA       string                  `json:"last_reviewed_sha,omitempty"`
	DiffBaseSHA           string                  `json:"diff_base_sha,omitempty"`
	AnalysisMode          string                  `json:"analysis_mode,omitempty"`
	FallbackReason        string                  `json:"fallback_reason,omitempty"`
	ErrorCode             string                  `json:"error_code,omitempty"`
	BlastCompletenessTier string                  `json:"blast_completeness_tier,omitempty"`
	FullSuiteVerified     bool                    `json:"full_suite_verified,omitempty"`
	FullSuiteFallback     string                  `json:"full_suite_fallback,omitempty"`
	Summary               SummaryCounts           `json:"summary"`
	GatesRun              []string                `json:"gates_run"`
	Coverage              CoverageSummary         `json:"coverage"`
	TestAttestation       TestAttestationSummary  `json:"test_attestation"`
	Blast                 BlastQualification      `json:"blast"`
	GraphEnrichment       *GraphEnrichment        `json:"graph_enrichment,omitempty"`
	Breaking              *BreakingQualification  `json:"breaking,omitempty"`
	DiffCheck             *DiffCheckQualification `json:"diff_check,omitempty"`
	Structural            *StructuralSummary      `json:"structural,omitempty"`
	Findings              []FindingItem           `json:"findings"`
	StubAllowed           []StubAllowedItem       `json:"stub_allowed"`
	Degraded              []DegradedItem          `json:"degraded"`
	Notices               []NoticeItem            `json:"notices"`
	SensitivePaths        []string                `json:"sensitive_paths"`
	DependencyPaths       []string                `json:"dependency_paths"`
	UnscannedPaths        []string                `json:"unscanned_paths,omitempty"`
}
