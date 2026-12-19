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

// SemanticConflictsOptions configures a `devmap semantic-conflicts` invocation.
type SemanticConflictsOptions struct {
	BaseRef string
	Limit   int
}

// SemanticSymbolRef identifies a symbol in a semantic conflict report.
type SemanticSymbolRef = MergeQueueSymbolRef

// SemanticSymbolLink identifies a 1-hop caller/callee link in a semantic conflict report.
type SemanticSymbolLink = MergeQueueSymbolLink

// SemanticConflictsReport is the decoded JSON output of `devmap semantic-conflicts --json`.
type SemanticConflictsReport struct {
	IndexState              string                 `json:"index_state"`
	RecoveryAction          *RecoveryAction        `json:"recovery_action,omitempty"`
	SourceFreshness         *SourceFreshness       `json:"source_freshness"`
	Repository              *RepositoryAttribution `json:"repository"`
	TargetA                 string                 `json:"target_a"`
	TargetB                 string                 `json:"target_b"`
	BaseHeadSHA             string                 `json:"base_head_sha,omitempty"`
	MergeBaseA              string                 `json:"merge_base_a,omitempty"`
	MergeBaseB              string                 `json:"merge_base_b,omitempty"`
	Status                  string                 `json:"status"`
	Verified                bool                   `json:"verified"`
	CSRGraphAvailable       bool                   `json:"csr_graph_available"`
	CSRGeneration           *uint64                `json:"csr_generation,omitempty"`
	DegradedReason          string                 `json:"degraded_reason,omitempty"`
	DiagnosticNote          string                 `json:"diagnostic_note,omitempty"`
	HasConflicts            *bool                  `json:"has_conflicts"`
	Relation                string                 `json:"relation,omitempty"`
	DirectDirtyNodeOverlap  int                    `json:"direct_dirty_node_overlap"`
	CallerCalleeLinkedNodes int                    `json:"caller_callee_linked_nodes"`
	DirectSymbols           []SemanticSymbolRef    `json:"direct_symbols,omitempty"`
	CallerCalleeLinks       []SemanticSymbolLink   `json:"caller_callee_links,omitempty"`
	DiagnosticsTruncated    bool                   `json:"diagnostics_truncated"`
	Truncated               bool                   `json:"truncated"`
}

// DecodeSemanticConflicts validates and decodes a `devmap semantic-conflicts --json` payload.
func DecodeSemanticConflicts(raw []byte) (*SemanticConflictsReport, error) {
	if len(raw) > maxBlastBytes {
		return nil, fmt.Errorf("devmap semantic-conflicts document exceeds %d bytes", maxBlastBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap semantic-conflicts did not return a JSON object")
	}
	var rep SemanticConflictsReport
	if err := json.Unmarshal(trimmed, &rep); err != nil {
		return nil, fmt.Errorf("decode devmap semantic-conflicts: %w", err)
	}
	switch rep.Status {
	case "clean", "conflicts", "degraded":
	default:
		return nil, fmt.Errorf("unknown semantic-conflicts status %q", rep.Status)
	}
	if strings.TrimSpace(rep.TargetA) == "" || strings.TrimSpace(rep.TargetB) == "" {
		return nil, errors.New("devmap semantic-conflicts missing required target_a or target_b")
	}
	if err := validateStrictReportEnvelope(trimmed, "semantic-conflicts", rep.IndexState, rep.SourceFreshness, rep.Repository); err != nil {
		return nil, err
	}
	return &rep, nil
}

// SemanticConflicts runs `devmap semantic-conflicts --json --allow-degraded` between targetA and targetB.
func (c *Client) SemanticConflicts(
	ctx context.Context,
	targetA string,
	targetB string,
	opts SemanticConflictsOptions,
) (*SemanticConflictsReport, error) {
	targetA = strings.TrimSpace(targetA)
	targetB = strings.TrimSpace(targetB)
	if targetA == "" || strings.HasPrefix(targetA, "-") || strings.ContainsAny(targetA, "\x00\r\n") {
		return nil, fmt.Errorf("semantic-conflicts target_a invalid: %q", targetA)
	}
	if targetB == "" || strings.HasPrefix(targetB, "-") || strings.ContainsAny(targetB, "\x00\r\n") {
		return nil, fmt.Errorf("semantic-conflicts target_b invalid: %q", targetB)
	}
	args := []string{"semantic-conflicts", "--allow-degraded"}
	if opts.BaseRef != "" {
		if strings.HasPrefix(opts.BaseRef, "-") || strings.ContainsAny(opts.BaseRef, "\x00\r\n") {
			return nil, fmt.Errorf("semantic-conflicts --base-ref invalid: %q", opts.BaseRef)
		}
		args = append(args, "--base-ref="+opts.BaseRef)
	}
	if opts.Limit > 0 {
		args = append(args, "--limit="+strconv.Itoa(opts.Limit))
	}
	args = append(args, targetA, targetB)

	out, err := c.invoke(ctx, c.Timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	// Exit code 1 indicates semantic conflicts while still emitting a valid JSON report.
	if rep, decErr := DecodeSemanticConflicts(out.stdout); decErr == nil {
		return rep, nil
	}
	if out.runErr != nil {
		return nil, out.failure("semantic-conflicts")
	}
	return DecodeSemanticConflicts(out.stdout)
}
