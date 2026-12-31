package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

const (
	maxExternalConflictPairs     = 1024
	maxExternalConflictJSONBytes = 1024 * 1024 // 1 MiB
)

// ExternalConflictPair represents a non-CSR conflict pair supplied by a caller
// (e.g. a textual 3-way conflict detected by `git merge-tree`).
type ExternalConflictPair struct {
	TargetA string   `json:"target_a"`
	TargetB string   `json:"target_b"`
	Source  string   `json:"source,omitempty"`
	Paths   []string `json:"paths,omitempty"`
}

// MergeQueuePlanOptions configures a `devmap merge-queue-plan` invocation.
type MergeQueuePlanOptions struct {
	BaseRef           string
	Limit             int
	MaxTargets        int
	NoMergeTree       bool
	ExternalConflicts []ExternalConflictPair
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
	CycleBreakEdge       bool                   `json:"cycle_break_edge,omitempty"`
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
	// BatchIndex names a batch only when the target is in one: a target left out
	// of every batch carries len(CompatibleBatches). Exclusion tells them apart.
	BatchIndex int `json:"batch_index"`
	Rank       int `json:"rank"`
	// ConflictsWithBase marks a target that does not merge cleanly into the
	// base, and BaseConflictPaths the files that stopped it.
	ConflictsWithBase bool     `json:"conflicts_with_base,omitempty"`
	BaseConflictPaths []string `json:"base_conflict_paths,omitempty"`
	// MergeUnverified marks a target whose merge could not be checked.
	MergeUnverified bool `json:"merge_unverified,omitempty"`
}

// Exclusion says why the target is in no compatible batch, or is empty when
// BatchIndex names the batch it is in.
func (t MergeQueueTargetRisk) Exclusion() string {
	switch {
	case t.ConflictsWithBase:
		return "excluded: conflicts with base"
	case t.MergeUnverified:
		return "excluded: merge not verified"
	default:
		return ""
	}
}

// OnlyOtherBaseConflicts reports whether the plan's conflict verdict rests
// wholly on targets other than head not merging into the base: no pair of
// targets conflicts, and head itself merges. That is those targets' problem,
// not head's. It is false when the plan does not hold head, or gives no base
// conflict to explain its verdict.
func (r *MergeQueuePlanReport) OnlyOtherBaseConflicts(head string) bool {
	if len(r.BaseConflicts) == 0 || len(r.ConflictMatrix) > 0 {
		return false
	}
	for _, c := range r.BaseConflicts {
		if c.Target == head {
			return false
		}
	}
	for _, t := range r.Targets {
		if t.Target == head {
			return !t.ConflictsWithBase
		}
	}
	return false
}

// MergeQueueBaseConflict is a target that does not merge cleanly into the base.
type MergeQueueBaseConflict struct {
	Target string   `json:"target"`
	Paths  []string `json:"paths,omitempty"`
}

// MergeQueueUnverifiedTarget is a target whose merge the planner could not
// check. The producer's `reason` is git's own text, which can spell a file
// name, so it is not decoded: the reports built from this type redact paths,
// not prose.
type MergeQueueUnverifiedTarget struct {
	Target string `json:"target"`
}

// CompatibleBatch groups zero-conflict targets that can land together.
type CompatibleBatch struct {
	BatchIndex     int      `json:"batch_index"`
	Targets        []string `json:"targets"`
	MaxRiskScore   uint64   `json:"max_risk_score"`
	TotalRiskScore uint64   `json:"total_risk_score"`
}

// RecoveryAction describes a structured remediation command when index_state is not ready.
type RecoveryAction struct {
	Command string `json:"command"`
	Summary string `json:"summary"`
}

// SourceFreshness carries the 4-field whole-tree source freshness verdict.
type SourceFreshness struct {
	Fresh         *bool   `json:"fresh"`
	GenerationID  *uint32 `json:"generation_id,omitempty"`
	Reason        string  `json:"reason,omitempty"`
	VerifiedAgeMS *uint64 `json:"verified_age_ms,omitempty"`
}

// RepositoryAttribution identifies the repository and store a CLI answer was read from.
type RepositoryAttribution struct {
	Root         string  `json:"root"`
	Store        *string `json:"store"`
	ResolvedFrom string  `json:"resolved_from,omitempty"`
}

// MergeQueuePlanReport is the decoded JSON output of `devmap merge-queue-plan --json`.
type MergeQueuePlanReport struct {
	IndexState        string                   `json:"index_state,omitempty"`
	RecoveryAction    *RecoveryAction          `json:"recovery_action,omitempty"`
	SourceFreshness   *SourceFreshness         `json:"source_freshness,omitempty"`
	Repository        *RepositoryAttribution   `json:"repository,omitempty"`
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
	// BaseConflicts and UnverifiedTargets name the targets that are in no
	// compatible batch. A plan with an unverified target is never Verified.
	BaseConflicts     []MergeQueueBaseConflict     `json:"base_conflicts,omitempty"`
	UnverifiedTargets []MergeQueueUnverifiedTarget `json:"unverified_targets,omitempty"`
	CompatibleBatches []CompatibleBatch            `json:"compatible_batches,omitempty"`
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
	if opts.NoMergeTree {
		args = append(args, "--no-merge-tree")
	}
	if len(opts.ExternalConflicts) > 0 {
		extFile, err := writeExternalConflictsTempFile(c.Root, opts.ExternalConflicts)
		if err != nil {
			return nil, err
		}
		defer os.Remove(extFile)
		args = append(args, "--external-conflicts-file="+extFile)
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

func writeExternalConflictsTempFile(repoRoot string, pairs []ExternalConflictPair) (string, error) {
	if len(pairs) > maxExternalConflictPairs {
		return "", fmt.Errorf("merge-queue-plan external_conflicts exceeds maximum of %d pairs", maxExternalConflictPairs)
	}
	for i, p := range pairs {
		a := strings.TrimSpace(p.TargetA)
		b := strings.TrimSpace(p.TargetB)
		if a == "" || strings.HasPrefix(a, "-") || strings.ContainsAny(a, "\x00\r\n") {
			return "", fmt.Errorf("merge-queue-plan external_conflicts[%d].target_a invalid: %q", i, p.TargetA)
		}
		if b == "" || strings.HasPrefix(b, "-") || strings.ContainsAny(b, "\x00\r\n") {
			return "", fmt.Errorf("merge-queue-plan external_conflicts[%d].target_b invalid: %q", i, p.TargetB)
		}
	}
	payload, err := json.Marshal(pairs)
	if err != nil {
		return "", fmt.Errorf("marshal merge-queue-plan external conflicts: %w", err)
	}
	if len(payload) > maxExternalConflictJSONBytes {
		return "", fmt.Errorf("merge-queue-plan external conflicts JSON exceeds %d bytes", maxExternalConflictJSONBytes)
	}

	tmp, err := os.CreateTemp("", "devmap-ext-conflicts-*.json")
	if err != nil {
		return "", fmt.Errorf("create external conflicts temp file: %w", err)
	}
	tmpPath := tmp.Name()
	cleanup := func() {
		_ = os.Remove(tmpPath)
	}

	if err := ensurePathOutsideRepo(repoRoot, tmpPath); err != nil {
		_ = tmp.Close()
		cleanup()
		return "", err
	}
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		cleanup()
		return "", fmt.Errorf("chmod external conflicts temp file: %w", err)
	}
	if _, err := tmp.Write(payload); err != nil {
		_ = tmp.Close()
		cleanup()
		return "", fmt.Errorf("write external conflicts temp file: %w", err)
	}
	if err := tmp.Close(); err != nil {
		cleanup()
		return "", fmt.Errorf("close external conflicts temp file: %w", err)
	}
	return tmpPath, nil
}

func ensurePathOutsideRepo(repoRoot, candidate string) error {
	if strings.TrimSpace(repoRoot) == "" {
		return nil
	}
	resolvedRoot, err := filepath.EvalSymlinks(repoRoot)
	if err != nil {
		resolvedRoot = filepath.Clean(repoRoot)
	}
	resolvedCand, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		resolvedCand = filepath.Clean(candidate)
	}
	rel, err := filepath.Rel(resolvedRoot, resolvedCand)
	if err != nil {
		return nil
	}
	if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
		return fmt.Errorf("refusing external conflicts file %q inside repository checkout", candidate)
	}
	return nil
}
