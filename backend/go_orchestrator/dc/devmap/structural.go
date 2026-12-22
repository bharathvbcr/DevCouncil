package devmap

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

// ErrGenerationDrift indicates that the DevMap store identity (DBPath) or
// GenerationID changed between sequential subprocess calls, so the results
// cannot be merged into a consistent snapshot.
var ErrGenerationDrift = errors.New("devmap index generation drift")

// ClonesOptions configures a `devmap --json clones` query.
type ClonesOptions struct {
	// Kind filters to "exact" or "structural"; empty queries both.
	Kind string
	// MinNodes raises the minimum AST node floor for this query.
	MinNodes int
	// Path restricts results to clone groups holding a symbol from this
	// repository-relative file or directory.
	Path string
	// Budget overrides the client's default token budget when > 0.
	Budget int
}

// CloneMember is one symbol belonging to a duplicate-code CloneGroup, matching
// rust/devmap-analyze/src/clones.rs.
type CloneMember struct {
	FilePath      string `json:"file_path"`
	SymbolName    string `json:"symbol_name"`
	QualifiedName string `json:"qualified_name"`
	SpanStart     int    `json:"span_start"`
	SpanEnd       int    `json:"span_end"`
	StartLine     int    `json:"start_line,omitempty"`
	EndLine       int    `json:"end_line,omitempty"`
}

// CloneGroup is a group of exact or structural duplicate symbol bodies,
// matching rust/devmap-analyze/src/clones.rs.
type CloneGroup struct {
	Kind           string        `json:"kind"`
	Signature      uint64        `json:"signature"`
	MinNodes       uint32        `json:"min_nodes"`
	Members        []CloneMember `json:"members"`
	MembersOmitted int           `json:"members_omitted"`
}

func (g CloneGroup) identified() bool { return len(g.Members) > 0 || g.Signature != 0 }

type cloneResponseWire struct {
	Items          []CloneGroup    `json:"items"`
	Hidden         int             `json:"hidden"`
	Shown          int             `json:"shown"`
	Total          int             `json:"total"`
	Truncated      bool            `json:"truncated"`
	Note           string          `json:"note"`
	WalkIncomplete string          `json:"walk_incomplete"`
	Resolution     json.RawMessage `json:"resolution"`
}

type cloneReportWire struct {
	Groups          cloneResponseWire `json:"groups"`
	SignedSymbols   int               `json:"signed_symbols"`
	UnsignedSymbols int               `json:"unsigned_symbols"`
}

// ClonesResult is the qualified result of `devmap --json clones`.
type ClonesResult struct {
	Groups                []CloneGroup
	Hidden                int
	Total                 int
	Truncated             bool
	Note                  string
	SignedSymbols         int
	UnsignedSymbols       int
	ResolutionUnavailable string
	Stale                 bool
	Degraded              []string
	Index                 *Status
}

// Clean reports whether the clone report is complete and current.
func (r ClonesResult) Clean() bool {
	return !r.Stale && r.Hidden == 0 && !r.Truncated && r.ResolutionUnavailable == "" && len(r.Degraded) == 0
}

// GodNode is a heavily-connected symbol in the code graph, matching
// rust/devmap-analyze/src/graph_intel.rs.
type GodNode struct {
	ID        string `json:"id"`
	Path      string `json:"path"`
	Name      string `json:"name"`
	Degree    uint32 `json:"degree"`
	FanIn     uint32 `json:"fan_in"`
	FanOut    uint32 `json:"fan_out"`
	SpanStart int    `json:"span_start,omitempty"`
	SpanEnd   int    `json:"span_end,omitempty"`
}

// ImportCycle is a strongly-connected component in the file import graph,
// matching rust/devmap-analyze/src/graph_intel.rs.
type ImportCycle struct {
	Nodes  []string `json:"nodes"`
	Length int      `json:"length"`
}

// Hotspot is a churn x coupling hotspot file, matching
// rust/devmap-analyze/src/graph_intel.rs.
type Hotspot struct {
	Path  string  `json:"path"`
	Churn uint32  `json:"churn"`
	FanIn uint32  `json:"fan_in"`
	Score float64 `json:"score"`
}

// GraphIntel holds the graph intelligence metrics emitted in code_graph.json.
type GraphIntel struct {
	GodNodes        []GodNode     `json:"god_nodes"`
	CircularImports []ImportCycle `json:"circular_imports"`
	Hotspots        []Hotspot     `json:"hotspots"`
}

// ManifestDiagnostics holds the manifest-derived structural diagnostics read
// from `devmap --json manifest`: unwired_candidates, unreachable_files,
// dead_clusters, and graph_intel.
type ManifestDiagnostics struct {
	GenerationID                int
	UnwiredCandidates           []string
	UnreachableFiles            []string
	DeadClusters                []DeadCluster
	DeadClustersTruncated       int
	DeadClustersIncomplete      string
	GraphIntel                  GraphIntel
	AnalysisStatus              string
	UnwiredExcludedCoverageLoss int
	UnwiredExcludedImportBlind  int
	Stale                       bool
	Degraded                    []string
	Index                       *Status
}

// CheckGenerationMatch verifies that all non-nil Status snapshots share the
// same store identity (DBPath) and GenerationID. Returns ErrGenerationDrift
// wrapped with details when drift is detected.
func CheckGenerationMatch(statuses ...*Status) error {
	var base *Status
	for _, st := range statuses {
		if st == nil {
			continue
		}
		if base == nil {
			base = st
			continue
		}
		if st.DBPath != base.DBPath || st.GenerationID != base.GenerationID {
			return fmt.Errorf("%w (before db=%q generation=%d; after db=%q generation=%d)",
				ErrGenerationDrift, base.DBPath, base.GenerationID, st.DBPath, st.GenerationID)
		}
	}
	return nil
}

// Clones queries `devmap --json clones` and verifies that store identity and
// generation matched before and after the subprocess call.
func (c *Client) Clones(ctx context.Context, opts ClonesOptions) (*ClonesResult, error) {
	if opts.Kind != "" && opts.Kind != "exact" && opts.Kind != "structural" {
		return nil, fmt.Errorf("clones kind must be exact or structural, got %q", opts.Kind)
	}
	if opts.MinNodes < 0 {
		return nil, fmt.Errorf("clones min_nodes must be >= 0, got %d", opts.MinNodes)
	}
	budget := opts.Budget
	if budget == 0 {
		budget = c.Budget
	}
	if budget <= 0 {
		budget = 2000
	}

	statusCtx := withCLIStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("check clones readiness: %w", err)
	}

	args := []string{"clones", "--budget", strconv.Itoa(budget)}
	if opts.Kind != "" {
		args = append(args, "--kind", opts.Kind)
	}
	if opts.MinNodes > 0 {
		args = append(args, "--min-nodes", strconv.Itoa(opts.MinNodes))
	}
	if opts.Path != "" {
		args = append(args, "--path", opts.Path)
	}

	var wire cloneReportWire
	if _, err := c.decode(ctx, &wire, c.Timeout, args...); err != nil {
		return nil, err
	}
	if err := assertShape("clones", wire.Groups.Items); err != nil {
		return nil, err
	}

	after, err := c.Status(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("qualify clones result with index status: %w", err)
	}
	if err := CheckGenerationMatch(before, after); err != nil {
		return nil, fmt.Errorf("clones snapshot inconsistent: %w", err)
	}

	res := &ClonesResult{
		Groups:                wire.Groups.Items,
		Hidden:                wire.Groups.Hidden,
		Total:                 wire.Groups.Total,
		Truncated:             wire.Groups.Truncated,
		Note:                  wire.Groups.Note,
		SignedSymbols:         wire.SignedSymbols,
		UnsignedSymbols:       wire.UnsignedSymbols,
		ResolutionUnavailable: parseResolutionUnavailable(wire.Groups.Resolution),
		Index:                 after,
	}
	if wire.Groups.WalkIncomplete != "" {
		res.Degraded = append(res.Degraded, "devmap clones walk incomplete: "+wire.Groups.WalkIncomplete)
	}
	if res.ResolutionUnavailable != "" {
		res.Degraded = append(res.Degraded, "devmap clones unavailable: "+res.ResolutionUnavailable)
	}
	if wire.Groups.Hidden > 0 || wire.Groups.Truncated {
		res.Degraded = append(res.Degraded,
			fmt.Sprintf("%d clone group(s) were suppressed by the budget", wire.Groups.Hidden))
	}
	appendStatusDegradations(after, &res.Stale, &res.Degraded)
	return res, nil
}

// StructuralManifest invokes `devmap --json manifest` into a temporary
// directory (never modifying repository artifacts), reads `code_graph.json` for
// `unwired_candidates`, `unreachable_files`, and `graph_intel`, and verifies
// store identity and generation across the subprocess call.
func (c *Client) StructuralManifest(ctx context.Context) (*ManifestDiagnostics, error) {
	statusCtx := withCLIStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("check manifest readiness: %w", err)
	}

	tmpDir, err := os.MkdirTemp("", "devmap-structural-*")
	if err != nil {
		return nil, fmt.Errorf("create temp dir for structural manifest: %w", err)
	}
	defer os.RemoveAll(tmpDir)

	mapPath := filepath.Join(tmpDir, "repo_map.json")
	graphPath := filepath.Join(tmpDir, "code_graph.json")

	timeout := c.Timeout
	if timeout < 2*time.Minute {
		timeout = 2 * time.Minute
	}
	var out struct {
		GenerationID int `json:"generation_id"`
	}
	if _, err := c.decode(ctx, &out, timeout,
		"manifest", ".", "--output", mapPath, "--graph-output", graphPath); err != nil {
		return nil, err
	}

	raw, err := os.ReadFile(graphPath)
	if err != nil {
		return nil, fmt.Errorf("read structural code_graph.json: %w", err)
	}
	var cg struct {
		UnwiredCandidates      []string      `json:"unwired_candidates"`
		UnreachableFiles       []string      `json:"unreachable_files"`
		DeadClusters           []DeadCluster `json:"dead_clusters"`
		DeadClustersTruncated  int           `json:"dead_clusters_truncated"`
		DeadClustersIncomplete *string       `json:"dead_clusters_incomplete"`
		Meta                   struct {
			GraphExportIncompleteReason *string       `json:"graph_export_incomplete_reason"`
			GraphExportStub             bool          `json:"graph_export_stub"`
			GodNodes                    []GodNode     `json:"god_nodes"`
			CircularImports             []ImportCycle `json:"circular_imports"`
			Hotspots                    []Hotspot     `json:"hotspots"`
			DevMapRust                  struct {
				GenerationID                int    `json:"generation_id"`
				AnalysisStatus              string `json:"analysis_status"`
				UnwiredExcludedCoverageLoss int    `json:"unwired_excluded_coverage_loss"`
				UnwiredExcludedImportBlind  int    `json:"unwired_excluded_import_blind"`
			} `json:"devmap_rust"`
		} `json:"meta"`
	}
	if err := json.Unmarshal(raw, &cg); err != nil {
		return nil, fmt.Errorf("decode structural code_graph.json: %w", err)
	}
	// A size-capped export is a stub with empty lists: they were not exported,
	// so they cannot be read as "nothing unwired".
	if cg.Meta.GraphExportStub || (cg.Meta.GraphExportIncompleteReason != nil && *cg.Meta.GraphExportIncompleteReason != "") {
		reason := "graph_export_stub"
		if cg.Meta.GraphExportIncompleteReason != nil && *cg.Meta.GraphExportIncompleteReason != "" {
			reason = *cg.Meta.GraphExportIncompleteReason
		}
		return nil, fmt.Errorf("structural code_graph.json export incomplete: %s", reason)
	}

	after, err := c.Status(statusCtx)
	if err != nil {
		return nil, fmt.Errorf("qualify structural manifest with index status: %w", err)
	}
	if err := CheckGenerationMatch(before, after); err != nil {
		return nil, fmt.Errorf("manifest snapshot inconsistent: %w", err)
	}
	genID := out.GenerationID
	if genID == 0 {
		genID = cg.Meta.DevMapRust.GenerationID
	}
	if genID > 0 && after.GenerationID > 0 && genID != after.GenerationID {
		return nil, fmt.Errorf("manifest generation %d disagrees with index generation %d: %w",
			genID, after.GenerationID, ErrGenerationDrift)
	}

	res := &ManifestDiagnostics{
		GenerationID:          genID,
		UnwiredCandidates:     cg.UnwiredCandidates,
		UnreachableFiles:      cg.UnreachableFiles,
		DeadClusters:          cg.DeadClusters,
		DeadClustersTruncated: cg.DeadClustersTruncated,
		GraphIntel: GraphIntel{
			GodNodes:        cg.Meta.GodNodes,
			CircularImports: cg.Meta.CircularImports,
			Hotspots:        cg.Meta.Hotspots,
		},
		AnalysisStatus:              cg.Meta.DevMapRust.AnalysisStatus,
		UnwiredExcludedCoverageLoss: cg.Meta.DevMapRust.UnwiredExcludedCoverageLoss,
		UnwiredExcludedImportBlind:  cg.Meta.DevMapRust.UnwiredExcludedImportBlind,
		Index:                       after,
	}
	if cg.DeadClustersIncomplete != nil && *cg.DeadClustersIncomplete != "" {
		res.DeadClustersIncomplete = *cg.DeadClustersIncomplete
		res.Degraded = append(res.Degraded, "dead cluster scan incomplete: "+res.DeadClustersIncomplete)
	}
	if cg.DeadClustersTruncated > 0 {
		res.Degraded = append(res.Degraded,
			fmt.Sprintf("%d dead cluster(s) were omitted by the cluster cap", cg.DeadClustersTruncated))
	}
	if res.AnalysisStatus != "" && !strings.EqualFold(res.AnalysisStatus, "ok") && !strings.EqualFold(res.AnalysisStatus, "complete") && !strings.EqualFold(res.AnalysisStatus, "converged") {
		res.Degraded = append(res.Degraded, "manifest analysis status degraded: "+res.AnalysisStatus)
	}
	appendStatusDegradations(after, &res.Stale, &res.Degraded)
	return res, nil
}

func appendStatusDegradations(status *Status, stale *bool, degraded *[]string) {
	if status == nil {
		return
	}
	if !status.IsFresh {
		*stale = true
		*degraded = append(*degraded,
			"the index is older than the working tree; these answers describe code as it was at the last build")
	}
	if status.PendingCount > 0 {
		*degraded = append(*degraded,
			fmt.Sprintf("%d file(s) are pending indexing", status.PendingCount))
	}
	if status.Quarantined > 0 {
		*degraded = append(*degraded,
			fmt.Sprintf("%d file(s) are quarantined and are not represented", status.Quarantined))
	}
}

func parseResolutionUnavailable(raw json.RawMessage) string {
	if len(raw) == 0 {
		return ""
	}
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &obj); err != nil || obj == nil {
		return ""
	}
	if reasonRaw, ok := obj["reason"]; ok {
		var reason string
		if json.Unmarshal(reasonRaw, &reason) == nil && reason != "" {
			return reason
		}
	}
	if unavailRaw, ok := obj["Unavailable"]; ok {
		var inner struct {
			Reason string `json:"reason"`
		}
		if json.Unmarshal(unavailRaw, &inner) == nil && inner.Reason != "" {
			return inner.Reason
		}
	}
	return ""
}
