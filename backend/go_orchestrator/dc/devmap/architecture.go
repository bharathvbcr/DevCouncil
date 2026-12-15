package devmap

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"strconv"
	"strings"
)

// ArchitectureOptions configures a live `devmap architecture --json` query.
type ArchitectureOptions struct {
	Subsystem string
	Layer     string
	Depth     *int
	Budget    int
}

// ArchitectureLayer summarizes one architectural layer from DevMap.
type ArchitectureLayer struct {
	Layer          string `json:"layer"`
	Rank           int    `json:"rank"`
	SubsystemCount int    `json:"subsystem_count"`
	FileCount      int    `json:"file_count"`
}

// ArchitectureSubsystem is one authoritative subsystem returned by
// `devmap architecture --json`.
type ArchitectureSubsystem struct {
	SubsystemID   string   `json:"subsystem_id"`
	Name          string   `json:"name"`
	Layer         string   `json:"layer"`
	ParentID      string   `json:"parent_id,omitempty"`
	Depth         int      `json:"depth"`
	Summary       string   `json:"summary"`
	CohesionScore float64  `json:"cohesion_score"`
	FileCount     int      `json:"file_count"`
	SymbolCount   int      `json:"symbol_count"`
	EntryPoints   []string `json:"entry_points"`
	OutboundEdges int      `json:"outbound_edges"`
	InboundEdges  int      `json:"inbound_edges"`
}

// ArchitectureEdge is one directed cross-subsystem dependency edge.
type ArchitectureEdge struct {
	SourceSubsystem string   `json:"source_subsystem"`
	TargetSubsystem string   `json:"target_subsystem"`
	EdgeCount       int      `json:"edge_count"`
	SampleEdges     []string `json:"sample_edges"`
}

// SubsystemManifestEntry is one canonical subsystem record inside SubsystemManifest.
type SubsystemManifestEntry struct {
	SubsystemID string `json:"subsystem_id"`
	Layer       string `json:"layer"`
	ParentID    string `json:"parent_id,omitempty"`
}

// SubsystemManifest is the versioned, canonical subsystem catalog emitted by
// `devmap architecture --json` for digest-pinned provenance checks.
type SubsystemManifest struct {
	SchemaVersion int                      `json:"schema_version"`
	GenerationID  int                      `json:"generation_id"`
	Subsystems    []SubsystemManifestEntry `json:"subsystems"`
}

// CanonicalJSON returns the deterministic JSON encoding and lowercase hex
// SHA-256 digest of m for passing to `dcverify evidence-check`.
func (m *SubsystemManifest) CanonicalJSON() ([]byte, string, error) {
	if m == nil {
		return nil, "", fmt.Errorf("subsystem manifest is nil")
	}
	raw, err := json.Marshal(m)
	if err != nil {
		return nil, "", err
	}
	sum := sha256.Sum256(raw)
	return raw, hex.EncodeToString(sum[:]), nil
}

// ArchitectureReport is the live JSON payload of `devmap architecture --json`.
type ArchitectureReport struct {
	GenerationID      int                     `json:"generation_id"`
	Layers            []ArchitectureLayer     `json:"layers"`
	Subsystems        []ArchitectureSubsystem `json:"subsystems"`
	Edges             []ArchitectureEdge      `json:"edges"`
	Shown             int                     `json:"shown"`
	Hidden            int                     `json:"hidden"`
	Total             int                     `json:"total"`
	Truncated         bool                    `json:"truncated"`
	TotalLayers       int                     `json:"total_layers"`
	EdgesShown        int                     `json:"edges_shown"`
	EdgesHidden       int                     `json:"edges_hidden"`
	EdgesTotal        int                     `json:"edges_total"`
	EdgesTruncated    bool                    `json:"edges_truncated"`
	Resolution        json.RawMessage         `json:"resolution"`
	SubsystemManifest *SubsystemManifest      `json:"subsystem_manifest,omitempty"`
}

// Available reports whether DevMap returned an available persisted generation.
func (r *ArchitectureReport) Available() bool {
	if r == nil || r.GenerationID <= 0 {
		return false
	}
	trimmed := bytes.TrimSpace(r.Resolution)
	if len(trimmed) > 0 && trimmed[0] == '{' {
		var obj map[string]json.RawMessage
		if json.Unmarshal(trimmed, &obj) == nil {
			if _, unavail := obj["Unavailable"]; unavail {
				return false
			}
		}
	}
	return true
}

// ArchCheckOptions configures a live `devmap arch-check --json` query.
type ArchCheckOptions struct {
	Config          string
	MinConfidence   *float64
	SinceGeneration *int
}

// SubsystemEdge is one cross-subsystem production edge reported by arch-check.
type SubsystemEdge struct {
	SourceSubsystem  string `json:"source_subsystem"`
	TargetSubsystem  string `json:"target_subsystem"`
	SourceFile       string `json:"source_file"`
	TargetFile       string `json:"target_file"`
	SourceSymbol     string `json:"source_symbol"`
	TargetSymbol     string `json:"target_symbol"`
	EdgeKind         string `json:"edge_kind"`
	ConfidenceMillis int64  `json:"confidence_millis"`
}

// SubsystemCycle is one strongly connected component of two or more subsystems.
type SubsystemCycle struct {
	Subsystems []string        `json:"subsystems"`
	Length     int             `json:"length"`
	EdgeCount  int             `json:"edge_count"`
	Edges      []SubsystemEdge `json:"edges"`
}

// BoundaryViolation is one cross-subsystem edge violating a declarative boundary rule.
type BoundaryViolation struct {
	RuleFrom string        `json:"rule_from"`
	RuleTo   string        `json:"rule_to"`
	Action   string        `json:"action"`
	Reason   string        `json:"reason,omitempty"`
	Edge     SubsystemEdge `json:"edge"`
}

// ArchCheckReport is the live JSON payload of `devmap arch-check --json`.
type ArchCheckReport struct {
	Available                bool                `json:"available"`
	GenerationID             *int                `json:"generation_id,omitempty"`
	MinConfidence            float64             `json:"min_confidence"`
	ConfigPath               string              `json:"config_path,omitempty"`
	SubsystemsAnalyzed       int                 `json:"subsystems_analyzed"`
	CrossSubsystemEdgesTotal int                 `json:"cross_subsystem_edges_total"`
	CrossSubsystemPairs      int                 `json:"cross_subsystem_pairs"`
	SubsystemCycles          []SubsystemCycle    `json:"subsystem_cycles"`
	SubsystemCyclesTotal     int                 `json:"subsystem_cycles_total"`
	BoundaryViolations       []BoundaryViolation `json:"boundary_violations"`
	BoundaryViolationsTotal  int                 `json:"boundary_violations_total"`
	MaxCycles                *int                `json:"max_cycles,omitempty"`
	BudgetExceeded           bool                `json:"budget_exceeded"`
	Passed                   bool                `json:"passed"`
	Note                     string              `json:"note,omitempty"`
}

// Architecture queries `devmap architecture --json` over the warm stdio MCP
// session or bounded CLI fallback.
func (c *Client) Architecture(ctx context.Context, opts ArchitectureOptions) (*ArchitectureReport, error) {
	if c == nil {
		return nil, fmt.Errorf("devmap client is nil")
	}
	if err := validateSafeToken("subsystem", opts.Subsystem, false); err != nil {
		return nil, err
	}
	if err := validateSafeToken("layer", opts.Layer, false); err != nil {
		return nil, err
	}
	budget := opts.Budget
	if budget == 0 {
		budget = c.Budget
	}
	if budget <= 0 {
		budget = 2000
	}
	if budget > 1_000_000 {
		return nil, fmt.Errorf("architecture budget must be in 1..1000000, got %d", budget)
	}
	args := []string{"architecture", "--budget", strconv.Itoa(budget)}
	if sub := strings.TrimSpace(opts.Subsystem); sub != "" {
		args = append(args, "--subsystem", sub)
	}
	if layer := strings.TrimSpace(opts.Layer); layer != "" {
		args = append(args, "--layer", layer)
	}
	if opts.Depth != nil {
		if *opts.Depth < 0 || *opts.Depth > 64 {
			return nil, fmt.Errorf("architecture depth must be in 0..64, got %d", *opts.Depth)
		}
		args = append(args, "--depth", strconv.Itoa(*opts.Depth))
	}
	var report ArchitectureReport
	if _, err := c.decode(ctx, &report, c.Timeout, args...); err != nil {
		return nil, err
	}
	return &report, nil
}

// ArchCheck queries `devmap arch-check --json` over the warm stdio MCP session
// or bounded CLI fallback.
func (c *Client) ArchCheck(ctx context.Context, opts ArchCheckOptions) (*ArchCheckReport, error) {
	if c == nil {
		return nil, fmt.Errorf("devmap client is nil")
	}
	if err := validateSafeToken("config", opts.Config, false); err != nil {
		return nil, err
	}
	args := []string{"arch-check"}
	if cfg := strings.TrimSpace(opts.Config); cfg != "" {
		args = append(args, "--config", cfg)
	}
	if opts.MinConfidence != nil {
		v := *opts.MinConfidence
		if math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v > 1 {
			return nil, fmt.Errorf("arch-check min_confidence must be in 0..1, got %g", v)
		}
		args = append(args, "--min-confidence", strconv.FormatFloat(v, 'g', -1, 64))
	}
	if opts.SinceGeneration != nil {
		if *opts.SinceGeneration < 1 {
			return nil, fmt.Errorf("arch-check since_generation must be >= 1, got %d", *opts.SinceGeneration)
		}
		args = append(args, "--since", strconv.Itoa(*opts.SinceGeneration))
	}
	var report ArchCheckReport
	if _, err := c.decode(ctx, &report, c.Timeout, args...); err != nil {
		return nil, err
	}
	return &report, nil
}
