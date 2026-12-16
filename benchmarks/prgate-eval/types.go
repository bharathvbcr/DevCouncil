package main

// PRCase is one labeled pull request fixture in the offline benchmark corpus.
type PRCase struct {
	ID                string            `json:"id"`
	Repo              string            `json:"repo"`
	Language          string            `json:"language"`
	SourceRef         string            `json:"source_ref"`
	Label             string            `json:"label"` // "clean" or "defect"
	DefectClass       string            `json:"defect_class,omitempty"`
	GrammarQuirk      string            `json:"grammar_quirk,omitempty"`
	BaseFiles         map[string]string `json:"base_files"`
	HeadFiles         map[string]string `json:"head_files"`
	CILinterVerdict   string            `json:"ci_linter_verdict"` // "pass" or "block"
	CILinterLatencyMS float64           `json:"ci_linter_latency_ms"`
	VanillaLLMRuns    []LLMRun          `json:"vanilla_llm_runs"`
}

// LLMRun is one repeat of a vanilla LLM reviewer baseline on a PRCase.
type LLMRun struct {
	Repeat    int     `json:"repeat"`
	Verdict   string  `json:"verdict"` // "pass" or "block"
	LatencyMS float64 `json:"latency_ms"`
	CostUSD   float64 `json:"cost_usd"`
	Model     string  `json:"model"`
}

// CheckResponse mirrors dcverify's v2 JSON output schema.
type CheckResponse struct {
	OK                 bool                 `json:"ok"`
	SchemaVersion      int                  `json:"schema_version"`
	Files              int                  `json:"files"`
	StubASTParsedFiles int                  `json:"stub_ast_parsed_files"`
	Findings           []WireFinding        `json:"findings"`
	StubASTDegraded    []string             `json:"stub_ast_degraded"`
	BinaryScanDegraded []BinaryScanDegraded `json:"binary_scan_degraded"`
	Error              string               `json:"error,omitempty"`
}

// WireFinding mirrors dcverify's WireFinding.
type WireFinding struct {
	Gate     string `json:"gate"`
	Severity string `json:"severity"`
	Strength string `json:"strength"`
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Message  string `json:"message"`
}

// BinaryScanDegraded mirrors dcverify's BinaryScanDegradedEntry.
type BinaryScanDegraded struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
}

// PRResult is the outcome of evaluating one PRCase with one dcverify binary.
type PRResult struct {
	ID              string   `json:"id"`
	Repo            string   `json:"repo"`
	Language        string   `json:"language"`
	Label           string   `json:"label"`
	DefectClass     string   `json:"defect_class,omitempty"`
	GrammarQuirk    string   `json:"grammar_quirk,omitempty"`
	Verdict         string   `json:"verdict"` // "pass", "block", "degraded"
	BlockingCount   int      `json:"blocking_count"`
	AdvisoryCount   int      `json:"advisory_count"`
	StubASTFallback bool     `json:"stub_ast_fallback"`
	DegradedPaths   []string `json:"degraded_paths,omitempty"`
	BlockingGates   []string `json:"blocking_gates,omitempty"`
	LatencyMS       float64  `json:"latency_ms"`
}

// ArmMetrics aggregates accuracy, degradation, latency, and cost for one arm.
type ArmMetrics struct {
	Name                       string  `json:"name"`
	Provenance                 string  `json:"provenance"`
	TotalPRs                   int     `json:"total_prs"`
	CleanPRs                   int     `json:"clean_prs"`
	DefectPRs                  int     `json:"defect_prs"`
	CIMissedDefects            int     `json:"ci_missed_defects"`
	TP                         int     `json:"tp"`
	FP                         int     `json:"fp"`
	TN                         int     `json:"tn"`
	FN                         int     `json:"fn"`
	Degraded                   int     `json:"degraded"`
	StubASTFallback            int     `json:"stub_ast_fallback"`
	FalseBlocks                int     `json:"false_blocks"`
	Precision                  float64 `json:"precision"`
	Recall                     float64 `json:"recall"`
	CIMissedRecall             float64 `json:"ci_missed_recall"`
	F1                         float64 `json:"f1"`
	FalseBlockRate             float64 `json:"false_block_rate"`
	DegradedRate               float64 `json:"degraded_rate"`
	FalseBlockPlusDegradedRate float64 `json:"false_block_plus_degraded_rate"`
	MedianLatencyMS            float64 `json:"median_latency_ms"`
	P95LatencyMS               float64 `json:"p95_latency_ms"`
	TotalCostUSD               float64 `json:"total_cost_usd"`
	Repeats                    int     `json:"repeats"`
}

// GateThresholds captures the release-blocking CI regression bounds.
type GateThresholds struct {
	MaxFalseBlockPlusDegraded float64 `json:"max_false_block_plus_degraded"`
	MinRecall                 float64 `json:"min_recall"`
}

// Summary is the top-level artifact written to benchmarks/results/prgate/summary.json.
type Summary struct {
	Schema              string         `json:"schema"`
	GeneratedAt         string         `json:"generated_at"`
	CorpusPath          string         `json:"corpus_path"`
	CorpusSize          int            `json:"corpus_size"`
	Repositories        []string       `json:"repositories"`
	RepoCounts          map[string]int `json:"repo_counts"`
	BaselineUnrepaired  ArmMetrics     `json:"baseline_unrepaired"`
	WithParseRepair     ArmMetrics     `json:"with_parse_repair"`
	StandardCILinter    ArmMetrics     `json:"standard_ci_linter"`
	VanillaLLM          ArmMetrics     `json:"vanilla_llm"`
	VanillaLLMPerRepeat []ArmMetrics   `json:"vanilla_llm_per_repeat"`
	GateThresholds      GateThresholds `json:"gate_thresholds"`
	BaselineGatePassed  bool           `json:"baseline_gate_passed"`
	RepairedGatePassed  bool           `json:"repaired_gate_passed"`
}

// DetailRow records paired A/B outcomes for one PR in details.jsonl.
type DetailRow struct {
	ID                 string   `json:"id"`
	Repo               string   `json:"repo"`
	Language           string   `json:"language"`
	Label              string   `json:"label"`
	DefectClass        string   `json:"defect_class,omitempty"`
	GrammarQuirk       string   `json:"grammar_quirk,omitempty"`
	BaselineUnrepaired PRResult `json:"baseline_unrepaired"`
	WithParseRepair    PRResult `json:"with_parse_repair"`
	CILinterVerdict    string   `json:"ci_linter_verdict"`
	VanillaLLMMajority string   `json:"vanilla_llm_majority"`
}
