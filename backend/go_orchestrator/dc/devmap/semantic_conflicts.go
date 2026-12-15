package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strconv"
	"strings"
	"time"
)

const (
	maxSemanticConflictsBytes = defaultMaxOutput
	defaultSemanticLimit      = 16
	maxSemanticLimit          = 128
)

// SemanticConflictsOptions configures a `devmap semantic-conflicts` invocation.
type SemanticConflictsOptions struct {
	TargetA string
	TargetB string
	BaseRef string
	Limit   int
}

// SemanticSymbolRef identifies a directly overlapping CSR symbol.
type SemanticSymbolRef struct {
	FilePath      string `json:"file_path"`
	QualifiedName string `json:"qualified_name"`
	Line          int    `json:"line,omitempty"`
}

// SemanticSymbolLink identifies a 1-hop caller -> callee semantic conflict link.
type SemanticSymbolLink struct {
	CallerFile   string `json:"caller_file"`
	CallerSymbol string `json:"caller_symbol"`
	CallerLine   int    `json:"caller_line,omitempty"`
	CalleeFile   string `json:"callee_file"`
	CalleeSymbol string `json:"callee_symbol"`
	CalleeLine   int    `json:"callee_line,omitempty"`
}

// SemanticConflictsReport is the decoded, validated output of
// `devmap semantic-conflicts --json`, paired with the atomic snapshot Status
// observed before and after execution.
type SemanticConflictsReport struct {
	TargetA                 string               `json:"target_a"`
	TargetB                 string               `json:"target_b"`
	BaseHeadSHA             string               `json:"base_head_sha,omitempty"`
	CSRGraphAvailable       bool                 `json:"csr_graph_available"`
	CSRGeneration           *uint64              `json:"csr_generation,omitempty"`
	DegradedReason          string               `json:"degraded_reason,omitempty"`
	HasConflicts            bool                 `json:"has_conflicts"`
	Relation                string               `json:"relation,omitempty"`
	DirectDirtyNodeOverlap  int                  `json:"direct_dirty_node_overlap"`
	CallerCalleeLinkedNodes int                  `json:"caller_callee_linked_nodes"`
	DirectSymbols           []SemanticSymbolRef  `json:"direct_symbols,omitempty"`
	CallerCalleeLinks       []SemanticSymbolLink `json:"caller_callee_links,omitempty"`
	DiagnosticsTruncated    bool                 `json:"diagnostics_truncated"`
	Truncated               bool                 `json:"truncated"`
	Index                   *Status              `json:"index,omitempty"`
}

// DecodeSemanticConflicts decodes and validates a `devmap semantic-conflicts --json`
// document, refusing missing required fields, negative counts, invalid repository
// paths, and oversized payloads.
func DecodeSemanticConflicts(raw []byte) (*SemanticConflictsReport, error) {
	if len(raw) > maxSemanticConflictsBytes {
		return nil, fmt.Errorf("devmap semantic-conflicts document exceeds %d bytes", maxSemanticConflictsBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap semantic-conflicts did not return a JSON object")
	}

	var w struct {
		TargetA                 *string              `json:"target_a"`
		TargetB                 *string              `json:"target_b"`
		BaseHeadSHA             *string              `json:"base_head_sha"`
		CSRGraphAvailable       *bool                `json:"csr_graph_available"`
		CSRGeneration           *uint64              `json:"csr_generation"`
		DegradedReason          *string              `json:"degraded_reason"`
		HasConflicts            *bool                `json:"has_conflicts"`
		Relation                *string              `json:"relation"`
		DirectDirtyNodeOverlap  *int                 `json:"direct_dirty_node_overlap"`
		CallerCalleeLinkedNodes *int                 `json:"caller_callee_linked_nodes"`
		DirectSymbols           []SemanticSymbolRef  `json:"direct_symbols"`
		CallerCalleeLinks       []SemanticSymbolLink `json:"caller_callee_links"`
		DiagnosticsTruncated    bool                 `json:"diagnostics_truncated"`
		Truncated               bool                 `json:"truncated"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap semantic-conflicts returned unparseable output: %w", err)
	}

	var missing []string
	for name, present := range map[string]bool{
		"target_a":                   w.TargetA != nil && strings.TrimSpace(*w.TargetA) != "",
		"target_b":                   w.TargetB != nil && strings.TrimSpace(*w.TargetB) != "",
		"csr_graph_available":        w.CSRGraphAvailable != nil,
		"has_conflicts":              w.HasConflicts != nil,
		"direct_dirty_node_overlap":  w.DirectDirtyNodeOverlap != nil,
		"caller_callee_linked_nodes": w.CallerCalleeLinkedNodes != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap semantic-conflicts lacks required field(s) %s", strings.Join(missing, ", "))
	}
	if *w.DirectDirtyNodeOverlap < 0 || *w.CallerCalleeLinkedNodes < 0 {
		return nil, fmt.Errorf("devmap semantic-conflicts carries negative conflict counts (direct=%d, links=%d)",
			*w.DirectDirtyNodeOverlap, *w.CallerCalleeLinkedNodes)
	}

	for i, sym := range w.DirectSymbols {
		if sym.FilePath != "" {
			if err := checkRepoPath(sym.FilePath); err != nil {
				return nil, fmt.Errorf("devmap semantic-conflicts direct_symbols[%d]: %w", i, err)
			}
		}
		if strings.TrimSpace(sym.QualifiedName) == "" {
			return nil, fmt.Errorf("devmap semantic-conflicts direct_symbols[%d] lacks qualified_name", i)
		}
		if sym.Line < 0 {
			return nil, fmt.Errorf("devmap semantic-conflicts direct_symbols[%d] has negative line %d", i, sym.Line)
		}
	}
	for i, link := range w.CallerCalleeLinks {
		if link.CallerFile != "" {
			if err := checkRepoPath(link.CallerFile); err != nil {
				return nil, fmt.Errorf("devmap semantic-conflicts caller_callee_links[%d].caller_file: %w", i, err)
			}
		}
		if link.CalleeFile != "" {
			if err := checkRepoPath(link.CalleeFile); err != nil {
				return nil, fmt.Errorf("devmap semantic-conflicts caller_callee_links[%d].callee_file: %w", i, err)
			}
		}
		if strings.TrimSpace(link.CallerSymbol) == "" || strings.TrimSpace(link.CalleeSymbol) == "" {
			return nil, fmt.Errorf("devmap semantic-conflicts caller_callee_links[%d] lacks symbol name", i)
		}
		if link.CallerLine < 0 || link.CalleeLine < 0 {
			return nil, fmt.Errorf("devmap semantic-conflicts caller_callee_links[%d] has negative line", i)
		}
	}

	res := &SemanticConflictsReport{
		TargetA:                 *w.TargetA,
		TargetB:                 *w.TargetB,
		CSRGraphAvailable:       *w.CSRGraphAvailable,
		CSRGeneration:           w.CSRGeneration,
		HasConflicts:            *w.HasConflicts,
		DirectDirtyNodeOverlap:  *w.DirectDirtyNodeOverlap,
		CallerCalleeLinkedNodes: *w.CallerCalleeLinkedNodes,
		DirectSymbols:           w.DirectSymbols,
		CallerCalleeLinks:       w.CallerCalleeLinks,
		DiagnosticsTruncated:    w.DiagnosticsTruncated,
		Truncated:               w.Truncated,
	}
	if w.BaseHeadSHA != nil {
		res.BaseHeadSHA = *w.BaseHeadSHA
	}
	if w.DegradedReason != nil {
		res.DegradedReason = *w.DegradedReason
	}
	if w.Relation != nil {
		res.Relation = *w.Relation
	}
	return res, nil
}

// SemanticConflicts executes `devmap semantic-conflicts` with host contract
// capability validation, atomic snapshot identity checks (`DBPath` and
// `GenerationID` before and after execution), and strict envelope decoding.
func (c *Client) SemanticConflicts(ctx context.Context, opts SemanticConflictsOptions) (*SemanticConflictsReport, error) {
	if err := validateSafeToken("target_a", opts.TargetA, false); err != nil || strings.TrimSpace(opts.TargetA) == "" {
		return nil, fmt.Errorf("semantic-conflicts --target-a needs a revision or path, got %q", opts.TargetA)
	}
	if err := validateSafeToken("target_b", opts.TargetB, false); err != nil || strings.TrimSpace(opts.TargetB) == "" {
		return nil, fmt.Errorf("semantic-conflicts --target-b needs a revision or path, got %q", opts.TargetB)
	}
	if err := validateSafeToken("base_ref", opts.BaseRef, false); err != nil {
		return nil, err
	}
	limit := opts.Limit
	if limit == 0 {
		limit = defaultSemanticLimit
	}
	if limit < 1 || limit > maxSemanticLimit {
		return nil, fmt.Errorf("semantic-conflicts limit must be in 1..%d, got %d", maxSemanticLimit, limit)
	}

	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	statusCtx := withCLIStatus(ctx)
	before, _, err := c.readStatus(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("check semantic_conflicts readiness: %w", err)
	}
	if err := validateAdvancedStatus(before, QuerySemanticConflicts); err != nil {
		return nil, err
	}

	args := []string{
		"semantic-conflicts",
		"--target-a=" + strings.TrimSpace(opts.TargetA),
		"--target-b=" + strings.TrimSpace(opts.TargetB),
		"--limit", strconv.Itoa(limit),
	}
	if base := strings.TrimSpace(opts.BaseRef); base != "" {
		args = append(args, "--base-ref="+base)
	}

	out, err := c.invoke(ctx, timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("semantic-conflicts")
	}

	res, err := DecodeSemanticConflicts(out.stdout)
	if err != nil {
		return nil, err
	}

	after, _, err := c.readStatus(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("qualify semantic_conflicts result with index status: %w", err)
	}
	if err := validateAdvancedStatus(after, QuerySemanticConflicts); err != nil {
		return nil, err
	}
	if after.DBPath != before.DBPath || after.GenerationID != before.GenerationID {
		return nil, fmt.Errorf("devmap index changed during semantic_conflicts (before db=%q generation=%d; after db=%q generation=%d); the answer cannot be qualified atomically",
			before.DBPath, before.GenerationID, after.DBPath, after.GenerationID)
	}

	res.Index = after
	return res, nil
}
