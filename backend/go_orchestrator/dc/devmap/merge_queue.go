package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
)

// MergeQueuePlanOptions configures a `devmap merge-queue-plan` invocation.
type MergeQueuePlanOptions struct {
	BaseRef    string
	Limit      int
	MaxTargets int
}

// MergeQueueSymbolRef identifies a symbol in a semantic conflict edge.
type MergeQueueSymbolRef struct {
	FilePath      string `json:"file_path"`
	QualifiedName string `json:"qualified_name"`
}

// MergeQueueSymbolLink identifies a 1-hop caller/callee link in a conflict edge.
type MergeQueueSymbolLink struct {
	CallerFile   string `json:"caller_file"`
	CallerSymbol string `json:"caller_symbol"`
	CalleeFile   string `json:"callee_file"`
	CalleeSymbol string `json:"callee_symbol"`
}

// MergeQueueConflictEdge is one conflicting pair in the N-by-N matrix.
type MergeQueueConflictEdge struct {
	TargetA              string                 `json:"target_a"`
	TargetB              string                 `json:"target_b"`
	Relation             string                 `json:"relation"`
	DirectSymbolOverlap  int                    `json:"direct_symbol_overlap"`
	PathAddAddCollisions int                    `json:"path_add_add_collisions"`
	CallerCalleeLinks    int                    `json:"caller_callee_links"`
	GitMergeTreeConflict bool                   `json:"git_merge_tree_conflict"`
	DirectSymbols        []MergeQueueSymbolRef  `json:"direct_symbols,omitempty"`
	AddedPathCollisions  []string               `json:"added_path_collisions,omitempty"`
	CallerCalleeEdges    []MergeQueueSymbolLink `json:"caller_callee_edges,omitempty"`
	MergeTreePaths       []string               `json:"merge_tree_paths,omitempty"`
	DependencyDirection  string                 `json:"dependency_direction,omitempty"`
}

// MergeQueueTargetRisk holds the per-target merge risk breakdown and rank.
type MergeQueueTargetRisk struct {
	Target         string `json:"target"`
	MergeBase      string `json:"merge_base,omitempty"`
	RiskScore      uint64 `json:"risk_score"`
	RiskTier       string `json:"risk_tier"`
	BlastRadius    int    `json:"blast_radius"`
	ConflictDegree int    `json:"conflict_degree"`
	TouchedSymbols int    `json:"touched_symbols"`
	HotFileOverlap int    `json:"hot_file_overlap"`
	BatchIndex     int    `json:"batch_index"`
	Rank           int    `json:"rank"`
}

// CompatibleBatch groups zero-conflict targets that can land together.
type CompatibleBatch struct {
	BatchIndex     int      `json:"batch_index"`
	Targets        []string `json:"targets"`
	MaxRiskScore   uint64   `json:"max_risk_score"`
	TotalRiskScore uint64   `json:"total_risk_score"`
}

// SourceFreshness reports whole-tree source freshness for the answered generation.
// Fresh == nil with Reason != nil means freshness was not verified.
type SourceFreshness struct {
	Fresh         *bool   `json:"fresh"`
	GenerationID  *uint32 `json:"generation_id,omitempty"`
	Reason        *string `json:"reason,omitempty"`
	VerifiedAgeMs *uint64 `json:"verified_age_ms,omitempty"`
}

// RecoveryAction provides a structured command and summary when IndexState is not "ready".
type RecoveryAction struct {
	Command string `json:"command"`
	Summary string `json:"summary"`
}

// RepositoryAttribution identifies the repository and store that produced a report.
type RepositoryAttribution struct {
	Root         string  `json:"root"`
	Store        *string `json:"store"`
	ResolvedFrom string  `json:"resolved_from,omitempty"`
}

// MergeQueuePlanReport is the decoded JSON output of `devmap merge-queue-plan --json`.
type MergeQueuePlanReport struct {
	IndexState        string                   `json:"index_state"`
	RecoveryAction    *RecoveryAction          `json:"recovery_action,omitempty"`
	SourceFreshness   *SourceFreshness         `json:"source_freshness"`
	Repository        *RepositoryAttribution   `json:"repository"`
	Status            string                   `json:"status"`
	Verified          bool                     `json:"verified"`
	CSRGraphAvailable bool                     `json:"csr_graph_available"`
	CSRGeneration     *uint64                  `json:"csr_generation,omitempty"`
	BaseHeadSHA       string                   `json:"base_head_sha,omitempty"`
	DegradedReason    string                   `json:"degraded_reason,omitempty"`
	DiagnosticNote    string                   `json:"diagnostic_note,omitempty"`
	HasConflicts      *bool                    `json:"has_conflicts"`
	TargetsRequested  int                      `json:"targets_requested"`
	TargetsAnalyzed   int                      `json:"targets_analyzed"`
	Truncated         bool                     `json:"truncated"`
	Targets           []MergeQueueTargetRisk   `json:"targets,omitempty"`
	RecommendedOrder  []string                 `json:"recommended_order,omitempty"`
	ConflictMatrix    []MergeQueueConflictEdge `json:"conflict_matrix,omitempty"`
	CompatibleBatches []CompatibleBatch        `json:"compatible_batches,omitempty"`
}

func validateStrictReportEnvelope(
	trimmed []byte,
	command string,
	indexState string,
	freshness *SourceFreshness,
	repo *RepositoryAttribution,
) error {
	var rawFields map[string]json.RawMessage
	if err := json.Unmarshal(trimmed, &rawFields); err != nil {
		return fmt.Errorf("decode devmap %s envelope: %w", command, err)
	}
	if _, ok := rawFields["index_state"]; !ok {
		return fmt.Errorf("devmap %s missing required field index_state", command)
	}
	switch indexState {
	case "ready", "missing_store", "unbuilt", "stale", "schema_mismatch", "degraded":
	default:
		return fmt.Errorf("devmap %s invalid index_state %q", command, indexState)
	}

	rawFreshness, ok := rawFields["source_freshness"]
	if !ok || freshness == nil {
		return fmt.Errorf("devmap %s missing required field source_freshness", command)
	}
	var freshnessObj map[string]json.RawMessage
	if err := json.Unmarshal(rawFreshness, &freshnessObj); err != nil || freshnessObj == nil {
		return fmt.Errorf("devmap %s source_freshness must be a JSON object", command)
	}
	if _, hasFresh := freshnessObj["fresh"]; !hasFresh {
		return fmt.Errorf("devmap %s source_freshness missing required field fresh", command)
	}

	rawRepo, ok := rawFields["repository"]
	if !ok || repo == nil {
		return fmt.Errorf("devmap %s missing required field repository", command)
	}
	var repoObj map[string]json.RawMessage
	if err := json.Unmarshal(rawRepo, &repoObj); err != nil || repoObj == nil {
		return fmt.Errorf("devmap %s repository must be a JSON object", command)
	}
	if strings.TrimSpace(repo.Root) == "" {
		return fmt.Errorf("devmap %s repository missing required field root", command)
	}
	if _, hasStore := repoObj["store"]; !hasStore {
		return fmt.Errorf("devmap %s repository missing required field store", command)
	}
	return nil
}

// DecodeMergeQueuePlan validates and decodes a `devmap merge-queue-plan --json` payload.
func DecodeMergeQueuePlan(raw []byte) (*MergeQueuePlanReport, error) {
	if len(raw) > maxBlastBytes {
		return nil, fmt.Errorf("devmap merge-queue-plan document exceeds %d bytes", maxBlastBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap merge-queue-plan did not return a JSON object")
	}
	var rep MergeQueuePlanReport
	if err := json.Unmarshal(trimmed, &rep); err != nil {
		return nil, fmt.Errorf("decode devmap merge-queue-plan: %w", err)
	}
	switch rep.Status {
	case "clean", "conflicts", "degraded":
	default:
		return nil, fmt.Errorf("unknown merge-queue-plan status %q", rep.Status)
	}
	if err := validateStrictReportEnvelope(trimmed, "merge-queue-plan", rep.IndexState, rep.SourceFreshness, rep.Repository); err != nil {
		return nil, err
	}
	return &rep, nil
}

// MergeQueuePlan runs `devmap merge-queue-plan --json --allow-degraded` over targets.
func (c *Client) MergeQueuePlan(
	ctx context.Context,
	targets []string,
	opts MergeQueuePlanOptions,
) (*MergeQueuePlanReport, error) {
	if len(targets) == 0 {
		return nil, errors.New("merge-queue-plan requires at least one target")
	}
	args := []string{"merge-queue-plan", "--allow-degraded"}
	if opts.BaseRef != "" {
		if strings.HasPrefix(opts.BaseRef, "-") || strings.ContainsAny(opts.BaseRef, "\x00\r\n") {
			return nil, fmt.Errorf("merge-queue-plan --base-ref invalid: %q", opts.BaseRef)
		}
		args = append(args, "--base-ref="+opts.BaseRef)
	}
	if opts.Limit > 0 {
		args = append(args, "--limit="+strconv.Itoa(opts.Limit))
	}
	if opts.MaxTargets > 0 {
		args = append(args, "--max-targets="+strconv.Itoa(opts.MaxTargets))
	}
	for _, t := range targets {
		t = strings.TrimSpace(t)
		if t == "" || strings.HasPrefix(t, "-") || strings.ContainsAny(t, "\x00\r\n") {
			return nil, fmt.Errorf("merge-queue-plan target invalid: %q", t)
		}
		args = append(args, t)
	}

	out, err := c.invoke(ctx, c.Timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	// Exit code 1 indicates semantic conflicts while still emitting a valid JSON report.
	if rep, decErr := DecodeMergeQueuePlan(out.stdout); decErr == nil {
		return rep, nil
	}
	if out.runErr != nil {
		return nil, out.failure("merge-queue-plan")
	}
	return DecodeMergeQueuePlan(out.stdout)
}
