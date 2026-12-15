package arch

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"path"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

// ProtectedBoundaryViolation attributes a touched path that crossed into a
// protected architectural layer or subsystem boundary.
type ProtectedBoundaryViolation struct {
	Path      string `json:"path"`
	Subsystem string `json:"subsystem"`
	Layer     string `json:"layer"`
}

// BoundaryEvaluation is the deterministic result of checking a set of touched
// repository paths against declared subsystem boundaries and protected layers.
type BoundaryEvaluation struct {
	GenerationDigest     string                       `json:"generation_digest,omitempty"`
	TouchedSubsystems    []string                     `json:"touched_subsystems,omitempty"`
	OutOfScopeSubsystems []string                     `json:"out_of_scope_subsystems,omitempty"`
	OutOfScopePaths      []string                     `json:"out_of_scope_paths,omitempty"`
	ProtectedViolations  []ProtectedBoundaryViolation `json:"protected_violations,omitempty"`
	DegradedReasons      []string                     `json:"degraded_reasons,omitempty"`
}

// SubsystemBlastSummary aggregates DevMap blast metrics for a single subsystem.
type SubsystemBlastSummary struct {
	Subsystem         string `json:"subsystem"`
	ChangedFilesCount int    `json:"changed_files_count"`
	SeedsCount        int    `json:"seeds_count"`
	ImpactedCount     int    `json:"impacted_count"`
	AffectedTests     int    `json:"affected_tests"`
}

// HierarchyAdapter is the single shared DevMap architectural hierarchy service
// consumed by FileGate (policy.SubsystemMap), verify, and prgate.
//
// It implements policy.SubsystemMap (AreaForPath, AreNeighbors,
// NeighborsArePermissive) without duplicating adjacency logic across callers.
// Until upstream DevMap exposes uncapped hierarchical subsystem neighbor queries
// over its RPC/CLI protocol, it backs adjacency queries with the DevMap-written
// code_graph.json artifact loaded via repomap.LoadIfPresent and augments
// provenance with live devmap.Client index status when configured.
type HierarchyAdapter struct {
	root   string
	client *devmap.Client
	graph  *repomap.Map
}

// LoadHierarchy loads the shared DevMap hierarchy adapter for root.
//
// When no code graph artifact exists on disk and client is nil, LoadHierarchy
// returns (nil, nil) so callers like FileGate preserve their existing
// repo_map.unavailable degradation contract. If the artifact exists but is
// unreadable or malformed, LoadHierarchy returns (nil, err).
func LoadHierarchy(root string, client *devmap.Client) (*HierarchyAdapter, error) {
	graphPath := repomap.CodeGraphPath(root)
	m, err := repomap.LoadIfPresent(graphPath)
	if err != nil {
		return nil, err
	}
	if m == nil && client == nil {
		return nil, nil
	}
	return &HierarchyAdapter{
		root:   root,
		client: client,
		graph:  m,
	}, nil
}

// NewHierarchyFromMap constructs a HierarchyAdapter from an already-loaded
// repomap.Map and optional devmap.Client. Returns nil if both are nil.
func NewHierarchyFromMap(m *repomap.Map, client *devmap.Client) *HierarchyAdapter {
	if m == nil && client == nil {
		return nil
	}
	root := ""
	if client != nil {
		root = client.Root
	}
	return &HierarchyAdapter{
		root:   root,
		client: client,
		graph:  m,
	}
}

// Client returns the underlying devmap.Client, if any.
func (h *HierarchyAdapter) Client() *devmap.Client {
	if h == nil {
		return nil
	}
	return h.client
}

// Areas returns the architectural areas from the underlying DevMap graph, if any.
func (h *HierarchyAdapter) Areas() []repomap.AreaSummary {
	if h == nil || h.graph == nil {
		return nil
	}
	return h.graph.Areas()
}

// AreaForPath implements policy.SubsystemMap. It resolves a repository-relative
// path to its hierarchical subsystem identifier.
func (h *HierarchyAdapter) AreaForPath(p string) (string, bool) {
	if h == nil || h.graph == nil {
		return "", false
	}
	return h.graph.AreaForPath(p)
}

// AreNeighbors implements policy.SubsystemMap. It reports whether two
// subsystems are adjacent in the DevMap coupling graph.
func (h *HierarchyAdapter) AreNeighbors(a, b string) bool {
	if h == nil || h.graph == nil {
		return false
	}
	return h.graph.AreNeighbors(a, b)
}

// NeighborsArePermissive implements policy.SubsystemMap so overly broad
// subsystem graphs remain visible to operators.
func (h *HierarchyAdapter) NeighborsArePermissive() bool {
	if h == nil || h.graph == nil {
		return false
	}
	return h.graph.NeighborsArePermissive()
}

// GenerationDigest returns a deterministic 64-hex SHA-256 digest binding the
// adapter's architectural answers to a specific DevMap index generation.
func (h *HierarchyAdapter) GenerationDigest(ctx context.Context) string {
	if h == nil {
		return ""
	}
	var parts []string
	if h.client != nil && ctx != nil {
		if st, err := h.client.Status(ctx); err == nil && st != nil && st.GenerationID > 0 {
			parts = append(parts, fmt.Sprintf("client_gen=%d", st.GenerationID))
			if st.DBPath != "" {
				parts = append(parts, "db="+st.DBPath)
			}
			parts = append(parts, fmt.Sprintf("nodes=%d:edges=%d", st.NodeCount, st.EdgeCount))
		}
	}
	if h.graph != nil {
		prov := h.graph.Provenance()
		parts = append(parts,
			fmt.Sprintf("graph_gen=%d", prov.GenerationID),
			"head="+prov.GeneratedHead,
			"indexed="+prov.IndexedHash,
			"fingerprint="+prov.ContentFingerprint,
			fmt.Sprintf("graph_nodes=%d", prov.Nodes),
		)
	}
	if len(parts) == 0 {
		return ""
	}
	sum := sha256.Sum256([]byte(strings.Join(parts, "\x00")))
	return hex.EncodeToString(sum[:])
}

// SubsystemsForPaths resolves each repository-relative path to its owning
// subsystem and returns the sorted, deduplicated subsystem list.
func (h *HierarchyAdapter) SubsystemsForPaths(paths []string) []string {
	if h == nil || len(paths) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(paths))
	for _, p := range paths {
		if area, ok := h.resolveArea(p); ok && area != "" {
			seen[area] = struct{}{}
		}
	}
	if len(seen) == 0 {
		return nil
	}
	out := make([]string, 0, len(seen))
	for area := range seen {
		out = append(out, area)
	}
	sort.Strings(out)
	return out
}

func (h *HierarchyAdapter) resolveArea(p string) (string, bool) {
	if area, ok := h.AreaForPath(p); ok && area != "" {
		return area, true
	}
	cleaned := normalizeSubsystem(p)
	if cleaned == "" {
		return "", false
	}
	dir := path.Dir(cleaned)
	if dir == "." || dir == "/" || dir == "" {
		return "", false
	}
	return dir, false
}

// AllowedCone computes the set of subsystems permitted by declaredSubsystems,
// optionally expanding by one hop of direct DevMap neighbors.
func (h *HierarchyAdapter) AllowedCone(declaredSubsystems []string, includeDirectNeighbors bool) map[string]bool {
	allowed := make(map[string]bool, len(declaredSubsystems))
	for _, raw := range declaredSubsystems {
		sub := normalizeSubsystem(raw)
		if sub != "" {
			allowed[sub] = true
		}
	}
	if !includeDirectNeighbors || h == nil || h.graph == nil || len(allowed) == 0 {
		return allowed
	}
	allAreas := h.graph.Areas()
	seeds := make([]string, 0, len(allowed))
	for sub := range allowed {
		seeds = append(seeds, sub)
	}
	for _, seed := range seeds {
		for _, candidate := range allAreas {
			name := candidate.Name
			if name == "" || allowed[name] {
				continue
			}
			if h.graph.AreNeighbors(seed, name) {
				allowed[name] = true
			}
		}
	}
	return allowed
}

// EvaluatePaths checks changed paths against declared allowedSubsystems and
// protectedLayers using the shared DevMap hierarchy.
func (h *HierarchyAdapter) EvaluatePaths(
	ctx context.Context,
	paths []string,
	allowedSubsystems []string,
	protectedLayers []string,
	includeDirectNeighbors bool,
) BoundaryEvaluation {
	eval := BoundaryEvaluation{}
	if h == nil || h.graph == nil {
		if len(allowedSubsystems) > 0 || len(protectedLayers) > 0 {
			eval.DegradedReasons = append(eval.DegradedReasons,
				"devmap hierarchy graph is unavailable; architectural boundary cannot be proved")
		}
		return eval
	}

	eval.GenerationDigest = h.GenerationDigest(ctx)
	prov := h.graph.Provenance()
	if prov.AnalysisStatus != "" && prov.AnalysisStatus != "complete" && prov.AnalysisStatus != "ok" {
		eval.DegradedReasons = append(eval.DegradedReasons,
			fmt.Sprintf("devmap graph analysis_status is %q; incomplete hierarchy cannot prove boundary containment", prov.AnalysisStatus))
	}

	explicitAllowed := make(map[string]bool, len(allowedSubsystems))
	for _, raw := range allowedSubsystems {
		if sub := normalizeSubsystem(raw); sub != "" {
			explicitAllowed[sub] = true
		}
	}
	allowedCone := h.AllowedCone(allowedSubsystems, includeDirectNeighbors)

	normProtected := make([]string, 0, len(protectedLayers))
	for _, raw := range protectedLayers {
		if layer := normalizeSubsystem(raw); layer != "" {
			normProtected = append(normProtected, layer)
		}
	}
	sort.Strings(normProtected)

	touchedSet := make(map[string]struct{})
	outSubSet := make(map[string]struct{})
	outPathSet := make(map[string]struct{})

	sortedPaths := append([]string(nil), paths...)
	sort.Strings(sortedPaths)

	for _, p := range sortedPaths {
		normPath := normalizeSubsystem(p)
		if normPath == "" {
			continue
		}
		area, indexed := h.AreaForPath(normPath)
		if !indexed || area == "" {
			if len(allowedSubsystems) > 0 || len(protectedLayers) > 0 {
				eval.DegradedReasons = append(eval.DegradedReasons,
					fmt.Sprintf("path %q is not mapped to any DevMap subsystem", normPath))
			}
			continue
		}
		touchedSet[area] = struct{}{}

		// Check protected layer crossings: a touch in a protected layer is a
		// violation unless that subsystem is explicitly listed in allowedSubsystems.
		for _, layer := range normProtected {
			if subsystemMatchesLayer(area, layer) && !subsystemInSet(area, explicitAllowed) {
				eval.ProtectedViolations = append(eval.ProtectedViolations, ProtectedBoundaryViolation{
					Path:      normPath,
					Subsystem: area,
					Layer:     layer,
				})
				break
			}
		}

		// Check allowed subsystem cone when explicitly declared.
		if len(allowedCone) > 0 && !subsystemInSet(area, allowedCone) {
			outSubSet[area] = struct{}{}
			outPathSet[normPath] = struct{}{}
		}
	}

	for sub := range touchedSet {
		eval.TouchedSubsystems = append(eval.TouchedSubsystems, sub)
	}
	sort.Strings(eval.TouchedSubsystems)

	for sub := range outSubSet {
		eval.OutOfScopeSubsystems = append(eval.OutOfScopeSubsystems, sub)
	}
	sort.Strings(eval.OutOfScopeSubsystems)

	for p := range outPathSet {
		eval.OutOfScopePaths = append(eval.OutOfScopePaths, p)
	}
	sort.Strings(eval.OutOfScopePaths)

	sort.Slice(eval.ProtectedViolations, func(i, j int) bool {
		if eval.ProtectedViolations[i].Subsystem != eval.ProtectedViolations[j].Subsystem {
			return eval.ProtectedViolations[i].Subsystem < eval.ProtectedViolations[j].Subsystem
		}
		if eval.ProtectedViolations[i].Path != eval.ProtectedViolations[j].Path {
			return eval.ProtectedViolations[i].Path < eval.ProtectedViolations[j].Path
		}
		return eval.ProtectedViolations[i].Layer < eval.ProtectedViolations[j].Layer
	})

	return eval
}

// AttributeBlast groups a DevMap Blast payload by owning subsystem using the
// shared DevMap hierarchy, returning deterministic per-subsystem counts sorted
// by subsystem ID.
func (h *HierarchyAdapter) AttributeBlast(blast *devmap.Blast) []SubsystemBlastSummary {
	if h == nil || blast == nil {
		return nil
	}
	bySub := make(map[string]*SubsystemBlastSummary)
	get := func(p string) *SubsystemBlastSummary {
		sub, ok := h.AreaForPath(p)
		if !ok || sub == "" {
			sub = "unattributed"
		}
		entry, exists := bySub[sub]
		if !exists {
			entry = &SubsystemBlastSummary{Subsystem: sub}
			bySub[sub] = entry
		}
		return entry
	}
	for _, f := range blast.ChangedFiles {
		get(f.Path).ChangedFilesCount++
	}
	for _, s := range blast.Seeds {
		get(s.FilePath).SeedsCount++
	}
	for _, imp := range blast.Impacted {
		get(imp.FilePath).ImpactedCount++
	}
	seenTests := make(map[string]struct{}, len(blast.Tests))
	for _, t := range blast.Tests {
		if _, dup := seenTests[t.Path]; dup {
			continue
		}
		seenTests[t.Path] = struct{}{}
		get(t.Path).AffectedTests++
	}
	if len(bySub) == 0 {
		return nil
	}
	out := make([]SubsystemBlastSummary, 0, len(bySub))
	for _, entry := range bySub {
		out = append(out, *entry)
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].Subsystem < out[j].Subsystem
	})
	return out
}

func normalizeSubsystem(raw string) string {
	s := strings.TrimSpace(strings.ReplaceAll(raw, "\\", "/"))
	s = strings.TrimPrefix(s, "./")
	s = strings.Trim(s, "/")
	if s == "" || s == "." {
		return ""
	}
	return path.Clean(s)
}

func subsystemMatchesLayer(subsystem, layer string) bool {
	return subsystem == layer || strings.HasPrefix(subsystem, layer+"/")
}

func subsystemInSet(subsystem string, set map[string]bool) bool {
	if set[subsystem] {
		return true
	}
	for allowed := range set {
		if subsystemMatchesLayer(subsystem, allowed) {
			return true
		}
	}
	return false
}
