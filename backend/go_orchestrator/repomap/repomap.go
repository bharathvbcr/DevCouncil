// Package repomap turns the code graph into the answers the policy gate needs.
//
// This is the unification. Before it, three consumers each had their own idea
// of repository structure: the write gate's neighbour rule had none at all and
// reported `repo_map.unavailable` on every unplanned write, the verifier
// classified scope by glob alone, and the code-intelligence tools did not
// exist. All three now read one graph.
//
// # Why this derives adjacency instead of reading it
//
// The obvious implementation is to read `subsystems[].neighbors` from the repo
// map artifact. Two things made that wrong, and both were found by looking at
// the artifact rather than at its documentation:
//
//  1. The Rust producer used to emit `"neighbors": []` unconditionally — the
//     field was a literal in its manifest writer — so a consumer could not tell
//     "this repository has no adjacent subsystems" from "this producer does not
//     compute the field". It now computes the field
//     (rust/devmap-query/src/manifest.rs) and says so in
//     `meta.devmap_rust.neighbors_computed`, which settles that question. It does not
//     make the field usable here: the list is capped per subsystem, and
//     `liveness_meta.subsystems.neighbors_truncated` reports when names were
//     cut, so an area missing from it is not evidence of non-adjacency.
//     Believing the field would make the gate deny neighbour-scope writes with
//     a reason that confidently states the subsystem is not a declared
//     neighbour.
//
//  2. The artifact's two halves used different vocabularies for the same word.
//     `files[].area` is a directory path, while `subsystems[].area` was the
//     graph community id (`community-4`), so the intersection of the two was
//     empty for all 132 files and a lookup joining them returned nothing every
//     time — and "nothing" is indistinguishable from "not adjacent".
//
//     This one is fixed in the producer as of DevCouncil 70ad30e (2026-08-17):
//     both fields now come from one rule, and a subsystem with no file under
//     its area is dropped rather than emitted. It is recorded in the past
//     tense rather than deleted because it is why this package does not join
//     those two fields, and because a consumer that trusted the field would
//     have been silently wrong for as long as it held — which is the reason
//     that outlives the specific defect.
//
// So adjacency is computed here from the edges: if a symbol in one area
// references a symbol in another, those areas are neighbours. That is evidence
// rather than a claim, it uses one vocabulary throughout, and it cannot be
// silently emptied by a producer that stubs a field. The cap in reason 1 alone
// still requires it, and this path reads the code graph's own `nodes[].area` — which
// was a directory prefix before the fix and after it — so neither the defect
// nor its repair changes what this package computes.
package repomap

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"sort"
	"strconv"
	"strings"
)

// node is the subset of a graph node this package reads.
type node struct {
	ID        string `json:"id"`
	Kind      string `json:"kind"`
	Path      string `json:"path"`
	Area      string `json:"area"`
	Community string `json:"community"`
}

type edge struct {
	Source     string `json:"source"`
	Target     string `json:"target"`
	Kind       string `json:"kind"`
	Confidence string `json:"confidence"`
}

// couplingKinds are the edge kinds that mean one area actually depends on
// another. `contains` and `member_of` are structural relations inside a single
// file and never cross an area; listing them would be harmless but misleading
// about what the relation means.
//
// This set and `is_area_coupling` in the kernel's manifest.rs are one relation
// computed twice — that writer's doc comment says as much — so they move
// together or they disagree about repository structure.
//
// `inherits`, `implements` and `routes_to` were missing while the weaker
// relations were admitted. Inheritance is the strongest coupling there is: a
// subclass cannot be understood or compiled without its base, which binds more
// tightly than any call. The omission was not evenly spread, either — imports
// are absent entirely in 24 of the 35 languages the extractor handles,
// including Java, C#, Swift, Kotlin and Scala, where inheritance is the
// primary way one area binds to another. Measured against the release binary
// on a two-directory Ruby corpus with no `require_relative`, the whole graph
// between the two areas was one edge:
//
//	inherits extracted | web/user.rb::UserRecord -> core/base.rb::BaseRecord
//
// Under the narrow set those areas were not adjacent, so the gate would have
// refused an edit spanning a subclass and the base class it derives from.
//
// Kinds the kernel emits and this set still excludes — `instantiates`,
// `subscribes_to`, `wired_to`, `depends_on`, `taint_flow` — are each arguably
// a coupling. This relation *widens* what a task may touch, so each needs its
// own evidence that it is a dependency rather than a coincidence before it
// earns that. They are a separate question, not an oversight.
var couplingKinds = map[string]bool{
	"calls": true, "references": true, "imports": true,
	"inherits": true, "implements": true, "routes_to": true,
}

// ConfidenceExtracted marks an edge whose target the analyser resolved rather
// than guessed.
//
// Only these create adjacency, and that is a deliberate narrowing. On this
// repository, edges marked `ambiguous` — the analyser could not determine which
// symbol a call reaches — account for 288 of the 431 linked area pairs, so
// admitting them roughly triples the neighbourhood. The consequence is not
// abstract: an ambiguous edge would let an agent write into another subsystem
// on the strength of a resolution the analyser itself declined to make. A scope
// decision has to rest on evidence, and a guess is the opposite of that.
const ConfidenceExtracted = "extracted"

type graph struct {
	Nodes []node `json:"nodes"`
	Edges []edge `json:"edges"`
	// SchemaVersion is a pointer so an absent key stays absent. Go's decoder
	// leaves a missing int at zero and reports no error, which made a document
	// declaring nothing about its schema indistinguishable from one declaring
	// the supported version — see Degraded, where that silence was the verdict.
	SchemaVersion      *int   `json:"schema_version"`
	GeneratedHead      string `json:"generated_head"`
	IndexedHash        string `json:"indexed_hash"`
	ContentFingerprint string `json:"content_fingerprint"`
	Meta               struct {
		// DevmapRust is the producer's own account of the run that wrote this
		// file. Every field here was being decoded and discarded, including
		// the generation stamp that is the only exact way to tell whether the
		// artifact and the index describe the same tree.
		DevmapRust struct {
			GenerationID             int    `json:"generation_id"`
			AnalysisStatus           string `json:"analysis_status"`
			EdgeEndpointsWithoutNode int    `json:"edge_endpoints_without_node"`
			// DistinctEdgeEndpointsWithoutNode is the same loss counted by
			// identity rather than by edge, and it is a pointer for the same
			// reason SchemaVersion is: the producers that predate the key emit
			// nothing, and "360 edges naming 0 distinct endpoints" is not a
			// smaller report but an impossible one.
			DistinctEdgeEndpointsWithoutNode *int `json:"distinct_edge_endpoints_without_node"`
			DuplicateEdgesDropped            int  `json:"duplicate_edges_dropped"`
			DuplicateNodeIDsDropped          int  `json:"duplicate_node_ids_dropped"`
			// RouteNodes and DuplicateRouteIDsDropped are pointers for the
			// reason DistinctEdgeEndpointsWithoutNode is: a producer that
			// predates them emits nothing, and that is not "no routes".
			RouteNodes               *int              `json:"route_nodes"`
			ContractNodes            *int              `json:"contract_nodes"`
			DuplicateRouteIDsDropped *int              `json:"duplicate_route_ids_dropped"`
			InventoryCappedFrom      *int              `json:"inventory_capped_from"`
			Unavailable              map[string]string `json:"unavailable"`
		} `json:"devmap_rust"`
	} `json:"meta"`
}

// SupportedSchema is the code-graph schema version this build was written
// against. A different one is reported rather than refused: see Degraded.
const SupportedSchema = 2

// Provenance is what the artifact says about the run that produced it.
//
// It exists because the gate reads this file rather than the index, and a file
// is a thing that persists after the index it came from has moved on. The
// producer stamps enough to detect that; nothing here read the stamp.
type Provenance struct {
	// Stamped reports whether the producer wrote a provenance block at all.
	// Its absence is why GenerationID zero cannot be read as "generation zero".
	Stamped bool `json:"stamped"`
	// SchemaDeclared reports whether the artifact named a schema version, and
	// is why SchemaVersion zero cannot be read as "the version this build
	// happens to be fine with". It is the same distinction Stamped draws, at
	// the field that decides whether every other one means what this build
	// thinks it means.
	SchemaDeclared bool   `json:"schema_declared"`
	SchemaVersion  int    `json:"schema_version"`
	GenerationID   int    `json:"generation_id"`
	Nodes          int    `json:"nodes"`
	AnalysisStatus string `json:"analysis_status,omitempty"`
	// Freshness stamp fields emitted by the producer.
	GeneratedHead      string `json:"generated_head,omitempty"`
	IndexedHash        string `json:"indexed_hash,omitempty"`
	ContentFingerprint string `json:"content_fingerprint,omitempty"`
	// InventoryCappedFrom is non-nil when the freshness inventory was cut at
	// max_indexed_files. A capped inventory never proves freshness.
	InventoryCappedFrom *int `json:"inventory_capped_from,omitempty"`
	// OrphanEndpoints counts edges the producer wrote whose endpoints are not
	// nodes in the same file. build skips exactly these, so each is a coupling
	// this map cannot see.
	OrphanEndpoints int `json:"orphan_endpoints"`
	// DistinctOrphanEndpoints counts the identities those edges point at, and
	// is nil when the producer does not emit it.
	//
	// It is carried alongside the edge count rather than instead of it because
	// the two answer different questions and the ratio is the diagnostic. On
	// this repository they are 360 and 167: edges lost to many different
	// missing symbols is a wide, shallow gap in the index — files that were
	// never read — while the same edges lost to a handful of identities is one
	// symbol the extractor failed on. The remedies are not the same, and the
	// edge count alone cannot tell an operator which they are looking at.
	DistinctOrphanEndpoints *int `json:"distinct_orphan_endpoints,omitempty"`
	DuplicateEdgesDropped   int  `json:"duplicate_edges_dropped"`
	DuplicateNodeIDsDropped int  `json:"duplicate_node_ids_dropped"`
	// RouteNodes counts the nodes the producer wrote for declared HTTP routes,
	// and DuplicateRouteIDsDropped the part of DuplicateNodeIDsDropped that was
	// route ids. The index counts symbols and never routes, so the node-count
	// check takes both out before it compares. Nil when the producer predates
	// them.
	RouteNodes               *int `json:"route_nodes,omitempty"`
	ContractNodes            *int `json:"contract_nodes,omitempty"`
	DuplicateRouteIDsDropped *int `json:"duplicate_route_ids_dropped,omitempty"`
}

// Map answers the two questions the neighbour rung asks.
type Map struct {
	// areaOf maps a repo-relative file path to its area.
	areaOf map[string]string
	// areas is the set of the values in areaOf, kept rather than counted and
	// discarded. AreaForPath answered "is this directory an area" by scanning
	// every entry of areaOf, once per ancestor level of the path — so judging
	// one write cost the size of the repository times the depth of the path,
	// on precisely the paths the scope rung exists to judge: the files created
	// during a turn, which are by definition not in the index. build already
	// computed this set to count areas; it now keeps it.
	areas map[string]bool
	// adjacent maps an area to the areas it references or is referenced by.
	adjacent map[string]map[string]bool
	// stats describe what was loaded, for the run report.
	stats Stats
	// prov is what the artifact said about its own derivation.
	prov Provenance
	// vocab records what build understood of the producer's wording. See
	// Degraded: a value this build does not recognise reduces the map rather
	// than failing it, and a reduced map that cannot say so is the failure this
	// package exists to prevent.
	vocab vocabulary
	// stampUnavailable records producer `meta.devmap_rust.unavailable` entries
	// for freshness digests, so Degraded can catch a stamp that claims both
	// computed and unavailable at once.
	stampUnavailable map[string]string
	// declaredAuxiliary holds the non-production auxiliary areas repo_map.json
	// lists, longest first.
	declaredAuxiliary []string
	// auxiliaryCategoryOf maps each declared auxiliary area to its category label.
	auxiliaryCategoryOf map[string]string
	// layerOf maps each known area to its architectural layer.
	layerOf map[string]string
	// manifestDegraded records any degradation noticed while overlaying
	// repo_map.json subsystem metadata.
	manifestDegraded []string
}

// repoMapManifest is what this package reads of repo_map.json. The first two
// lists are samples: DevMap writes at most 64 entries of each. Files is not, and
// each of its rows names the file's area whether or not that area was listed, so
// Files decides which area a file is in and the lists only describe areas.
type repoMapManifest struct {
	Subsystems     []repoMapSubsystem     `json:"subsystems"`
	AuxiliaryAreas []repoMapAuxiliaryArea `json:"auxiliary_areas,omitempty"`
	Files          []repoMapFile          `json:"files"`
}

type repoMapSubsystem struct {
	Area  string `json:"area"`
	Layer string `json:"layer"`
}

type repoMapAuxiliaryArea struct {
	Area     string `json:"area"`
	Category string `json:"category"`
	Layer    string `json:"layer"`
}

type repoMapFile struct {
	Path string `json:"path"`
	Area string `json:"area"`
}

// vocabulary is what build observed of the producer's field values, kept so
// Degraded can distinguish "the analyser resolved nothing" from "this build
// understood nothing the analyser said".
type vocabulary struct {
	// declaredAreas counts nodes that carried an area of their own.
	declaredAreas int
	// couplingRecognised counts coupling edges whose confidence this build
	// read as resolved.
	couplingRecognised int
	// couplingRejected counts coupling edges skipped for their confidence.
	couplingRejected int
	// rejectedValues are the distinct confidence values that caused those
	// skips, so a report can name what it did not understand.
	rejectedValues map[string]bool
}

// Stats describe a loaded map, so a caller can say what it is reasoning over.
type Stats struct {
	Files       int `json:"files"`
	Areas       int `json:"areas"`
	Edges       int `json:"edges"`
	Adjacencies int `json:"adjacencies"`
	// AmbiguousSkipped counts coupling edges excluded because the analyser did
	// not resolve them. Reported rather than dropped silently: it is the
	// difference between "these areas are not coupled" and "we could not tell",
	// and on a repository where it dominates, the neighbour rule is narrower
	// than an operator might assume.
	AmbiguousSkipped int `json:"ambiguous_skipped"`
	// MaxDegree is the largest number of neighbours any one area has. A value
	// approaching Areas means the rule permits nearly any write, which is a
	// property of the codebase rather than a defect, and an operator should be
	// able to see it before relying on the rule.
	MaxDegree int `json:"max_degree"`
	// WidestArea names that area.
	WidestArea string `json:"widest_area,omitempty"`
}

// Permissive reports whether the neighbour relation covers most of the
// repository, in which case the rule is close to allowing everything.
//
// The ratio used to be guarded by `Areas > 2`, and that clause excluded the two
// graphs that are the *most* permissive of all. For a complete neighbour graph
// MaxDegree is Areas-1, so `MaxDegree*2 >= Areas` holds at every Areas >= 2:
// the clause was the only thing keeping the small total cases quiet, and a
// repository where every area neighbours every other was reported as not
// permissive at two areas and permissive at three — the same relation, opposite
// verdicts, decided by a threshold that had nothing to do with how wide the
// relation was. An allow qualified in one repository and clean in a strictly
// more permissive one is a check reporting that it meant something when it
// could not have.
//
// One area is stronger still, and the ratio cannot express it: an area has no
// neighbours to count when there is nothing to be adjacent to, so the widest
// degree is zero while every indexed file sits in the same subsystem as every
// planned one. It is stated separately rather than folded into the arithmetic,
// because it is a different fact — not "the relation is wide" but "there is no
// relation to be outside of".
//
// Zero areas is not permissive. Nothing is indexed, so the rung answers
// "unknown" rather than "yes", and the policy layer records that as its own
// degradation; calling it permissive would name the wrong defect.
func (s Stats) Permissive() bool {
	if s.Areas <= 0 {
		return false
	}
	if s.Areas == 1 {
		return true
	}
	return s.MaxDegree*2 >= s.Areas
}

// Stats returns what was loaded.
func (m *Map) Stats() Stats { return m.stats }

// MaxGraphBytes bounds the artifact this build will read.
//
// Every other payload the harness takes from another process is bounded — the
// reply on devmap's stdout at 64 MiB, its stderr at 4 MiB, the adoption check's
// marker scan to a 64 KiB window, the retained notices, the preserved copies —
// and this read, the largest of all of them, was not. The code graph for this
// repository is 20 MiB and grows with the tree, it is written by a binary from
// another repository, and it is read at session start, which is the one moment
// there is nothing to fall back on.
//
// The cost is not the file. Loading it holds the bytes and the decoded tree at
// once: 59 MiB of allocation for a 13.5 MiB artifact, measured by
// BenchmarkLoadRealisticGraph/verbose, so the bound has to be set against
// several times itself in transient memory. At 1.5 KiB per node this admits a
// graph of some 170,000 symbols, which is a very large monorepo, and refuses
// the runaway or corrupt file that would otherwise be read in full before
// anything noticed its size.
//
// It bounds both wires. The interned encoding is smaller for the same graph —
// 17 MB against 85 MB on a 4,499-file corpus — and costs less to load, but its
// string table and row indices are still proportional to the file, and the
// producer is what decides which of the two a consumer is pointed at. A bound
// that held on one encoding and not the other would be no bound at all.
//
// Refusing is the right failure. A caller that cannot load the map records the
// scope rung as unavailable, which is the same honest answer it gives for a
// repository that has never been indexed — where reading the file would instead
// take the memory of the process that was about to report it.
const MaxGraphBytes int64 = 256 << 20

// Load reads a code graph artifact, and nothing else.
//
// It takes a graph's path and does not guess where a manifest might be. It used
// to look for a repo_map.json beside the graph, which is not where DevMap puts
// one (RepoMapRelPath), so the lookup never found a real build's manifest. A
// caller with a repository root wants LoadForRoot, and one holding both paths
// LoadWithManifest.
//
// An empty graph is an error rather than an empty map. A Map with no files
// answers "unknown area" to every question, which the policy layer records as a
// degradation — correct but useless — whereas an error at load time tells the
// caller to build the index. The distinction is the difference between a gate
// that knows it is blind and one that reports blindness on every decision.
func Load(graphPath string) (*Map, error) { return loadBounded(graphPath, MaxGraphBytes) }

// LoadWithManifest reads a code graph and overlays the subsystems the manifest
// at repoMapPath declares, with adjacency still computed from the graph's
// edges. A manifest that cannot be read, or whose stamp does not show that it
// came from the same build as the graph, is an error: the caller named the pair.
// Whether the pair describes a working tree as it is now is not asked here,
// because no tree was named; LoadForRoot asks it.
func LoadWithManifest(graphPath, repoMapPath string) (*Map, error) {
	g, err := readGraph(graphPath, MaxGraphBytes)
	if err != nil {
		return nil, err
	}
	manifest, stamp, err := readRepoMapManifest(repoMapPath, MaxGraphBytes)
	if err != nil {
		return nil, err
	}
	if reasons := manifestMismatch(manifest, stamp, g); len(reasons) > 0 {
		return nil, fmt.Errorf("repomap: %s was not written with %s: %s", repoMapPath, graphPath, strings.Join(reasons, "; "))
	}
	return overlayManifest(g, manifest, stamp), nil
}

// LoadForRoot loads root's code graph and the subsystems its manifest declares,
// both from the resolved state directory (CodeGraphPath, RepoMapPath).
//
// The four states of the two files, each with its own answer:
//
//   - neither exists: nil and no error, the index was never built;
//   - only the manifest exists: nil and an error wrapping ErrNotBuilt, because
//     subsystems without couplings are not a map;
//   - only the graph exists, or the manifest is unreadable, oversized, linked, or
//     not shown to be DevMap's current account of root's files: the map the
//     graph alone gives, with the reason in Degraded;
//   - both, from one build and current: the graph with the declared subsystems
//     applied.
//
// The third is why a bad manifest never widens the write gate. Whether the pair
// is current is DevMap's to say, so this runs `devmap status` once (see
// indexStatus.currentFor) when there is a manifest to ask about, and a DevMap that cannot be
// asked, or has not answered after StatusTimeout, leaves the manifest out. The map
// is not checked again after it is loaded.
func LoadForRoot(root string) (*Map, error) {
	return LoadForRootContext(context.Background(), root, nil)
}

// LoadForRootContext is LoadForRoot for a caller with a deadline, which then
// replaces StatusTimeout, or that judges an agent by the map.
//
// agentMayWrite, when it is not nil, says whether the judged agent could write a file.
// Then the code graph too must be shown to be the one root's own store wrote, from an
// index made of root's files. The agent can have DevMap replace the graph or the store
// without a lease, and every coupling in the graph opens a directory to it. A graph that
// is only out of date passes; any other gives no map and an error wrapping ErrUnvouched,
// and so does a DevMap that cannot be asked, does not say, or has not answered when ctx
// ends. A file, a store or a devmap that the agent could write vouches for nothing.
//
// With a nil agentMayWrite the graph is used whoever wrote it, for labels and reports.
func LoadForRootContext(ctx context.Context, root string, agentMayWrite func(path string) bool) (*Map, error) {
	return loadForRoot(root, MaxGraphBytes, checksFor(ctx, root, agentMayWrite))
}

// loadBounded is Load with the bound as an argument, so a test can drive the
// refusal without producing a quarter of a gigabyte to reach it.
func loadBounded(graphPath string, max int64) (*Map, error) {
	g, err := readGraph(graphPath, max)
	if err != nil {
		return nil, err
	}
	return build(g), nil
}

// readGraph reads and decodes a code graph that holds at least one node.
func readGraph(graphPath string, max int64) (graph, error) {
	file, err := os.Open(graphPath)
	if err != nil {
		return graph{}, fmt.Errorf("repomap: reading %s: %w", graphPath, err)
	}
	defer file.Close()

	raw, err := readBounded(file, max)
	if err != nil {
		return graph{}, fmt.Errorf("repomap: reading %s: %w", graphPath, err)
	}
	return parseGraph(raw, graphPath)
}

// parseGraph decodes the bytes of the code graph at graphPath, which must hold at
// least one node.
func parseGraph(raw []byte, graphPath string) (graph, error) {
	g, err := decodeGraph(raw)
	if err != nil {
		// A layout this build cannot read is a different report from a file it
		// cannot parse, and keeping them apart is the difference between "the
		// producer moved ahead of this harness" and "the artifact is damaged".
		// They send an operator to different places.
		if errors.Is(err, ErrUnknownCompactLayout) {
			return graph{}, fmt.Errorf("repomap: %s: %w", graphPath, err)
		}
		return graph{}, fmt.Errorf("repomap: %s is not a code graph: %w", graphPath, err)
	}
	if len(g.Nodes) == 0 {
		return graph{}, fmt.Errorf("repomap: %s holds no nodes; the index has not been built", graphPath)
	}
	return g, nil
}

// readBounded reads a source whole, or refuses it for being larger than max.
//
// The size is checked twice and the second check is the one that matters. A
// stat is a claim about the file as it was a moment ago, and the case this
// bound exists for — a producer rewriting the artifact while a session starts —
// is exactly the case where the file is longer than the stat that preceded the
// read. So the stat gives the cheap refusal before any bytes move, and the read
// itself is limited to one byte past the bound, which holds whatever stat said
// and whatever the source turns out to be.
func readBounded(source *os.File, max int64) ([]byte, error) {
	tooLarge := func(size int64, known bool) error {
		if known {
			return fmt.Errorf("the artifact is %d bytes, larger than the %d byte bound this build "+
				"reads; it was refused rather than loaded, because reading it costs several times "+
				"its own size in memory and a file this large is a producer that has gone wrong",
				size, max)
		}
		return fmt.Errorf("the artifact is larger than the %d byte bound this build reads and was "+
			"refused rather than loaded; its size was not knowable in advance, so the read itself "+
			"was stopped at the bound", max)
	}

	// A regular file answers for its own length; a pipe, device or stream does
	// not, and reports zero. Only the first can be refused before it is read.
	var size int64
	if info, err := source.Stat(); err == nil && info.Mode().IsRegular() {
		size = info.Size()
		if size > max {
			return nil, tooLarge(size, true)
		}
	}

	// Sized from the stat so the ordinary case is one allocation rather than
	// the doubling io.ReadAll would do; the spare byte is what a source that
	// grew past its own stat lands in.
	capacity := size + 1
	if capacity < 4<<10 {
		capacity = 4 << 10
	}
	raw := make([]byte, 0, capacity)
	limited := io.LimitReader(source, max+1)
	for {
		if len(raw) == cap(raw) {
			raw = append(raw, 0)[:len(raw)]
		}
		n, err := limited.Read(raw[len(raw):cap(raw)])
		raw = raw[:len(raw)+n]
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, err
		}
	}
	if int64(len(raw)) > max {
		return nil, tooLarge(int64(len(raw)), false)
	}
	return raw, nil
}

func build(g graph) *Map {
	return buildWithManifest(g, nil)
}

func buildWithManifest(g graph, manifest *repoMapManifest) *Map {
	m := &Map{
		areaOf:   map[string]string{},
		adjacent: map[string]map[string]bool{},
		layerOf:  map[string]string{},
		vocab:    vocabulary{rejectedValues: map[string]bool{}},
	}
	rust := g.Meta.DevmapRust
	m.prov = Provenance{
		// A block with no generation in it is the same as no block: what makes
		// the stamp usable is that it names a generation, not that the key
		// existed.
		Stamped:                 rust.GenerationID > 0,
		SchemaDeclared:          g.SchemaVersion != nil,
		GenerationID:            rust.GenerationID,
		Nodes:                   len(g.Nodes),
		AnalysisStatus:          rust.AnalysisStatus,
		GeneratedHead:           g.GeneratedHead,
		IndexedHash:             g.IndexedHash,
		ContentFingerprint:      g.ContentFingerprint,
		OrphanEndpoints:         rust.EdgeEndpointsWithoutNode,
		DuplicateEdgesDropped:   rust.DuplicateEdgesDropped,
		DuplicateNodeIDsDropped: rust.DuplicateNodeIDsDropped,
	}
	// Copied rather than aliased, for the reason given below for the distinct
	// orphan count.
	if n := rust.RouteNodes; n != nil {
		v := *n
		m.prov.RouteNodes = &v
	}
	if n := rust.ContractNodes; n != nil {
		v := *n
		m.prov.ContractNodes = &v
	}
	if n := rust.DuplicateRouteIDsDropped; n != nil {
		v := *n
		m.prov.DuplicateRouteIDsDropped = &v
	}
	if len(rust.Unavailable) > 0 {
		m.stampUnavailable = make(map[string]string, len(rust.Unavailable))
		for k, v := range rust.Unavailable {
			m.stampUnavailable[k] = v
		}
	}
	if g.SchemaVersion != nil {
		m.prov.SchemaVersion = *g.SchemaVersion
	}
	if n := rust.DistinctEdgeEndpointsWithoutNode; n != nil {
		// Copied rather than aliased: the pointer travels out of this package
		// on every Provenance, and one that still pointed into the decoded
		// document would let a caller alter what the next one reads.
		distinct := *n
		m.prov.DistinctOrphanEndpoints = &distinct
	}
	if c := rust.InventoryCappedFrom; c != nil {
		capped := *c
		m.prov.InventoryCappedFrom = &capped
	}

	// What repo_map.json says of the areas it lists, and which area it puts each
	// file in.
	manifestFileArea := map[string]string{}
	var declared []string
	if manifest != nil {
		seen := make(map[string]bool, len(manifest.Subsystems)+len(manifest.AuxiliaryAreas))
		declare := func(area, layer string) (string, bool) {
			a := normalize(area)
			if a == "" || a == "." || seen[a] {
				return "", false
			}
			seen[a] = true
			declared = append(declared, a)
			if m.layerOf[a] = strings.TrimSpace(layer); m.layerOf[a] == "" {
				m.layerOf[a] = InferLayer(a)
			}
			return a, true
		}
		for _, sub := range manifest.Subsystems {
			declare(sub.Area, sub.Layer)
		}
		m.auxiliaryCategoryOf = make(map[string]string, len(manifest.AuxiliaryAreas))
		for _, aux := range manifest.AuxiliaryAreas {
			a, ok := declare(aux.Area, aux.Layer)
			if !ok {
				continue
			}
			m.declaredAuxiliary = append(m.declaredAuxiliary, a)
			if cat := strings.TrimSpace(aux.Category); cat != "" {
				m.auxiliaryCategoryOf[a] = cat
			}
		}
		sort.Slice(m.declaredAuxiliary, func(i, j int) bool {
			if len(m.declaredAuxiliary[i]) != len(m.declaredAuxiliary[j]) {
				return len(m.declaredAuxiliary[i]) > len(m.declaredAuxiliary[j])
			}
			return m.declaredAuxiliary[i] < m.declaredAuxiliary[j]
		})
		for _, f := range manifest.Files {
			fp := normalize(f.Path)
			fa := normalize(f.Area)
			if fp != "" && fa != "" {
				manifestFileArea[fp] = fa
			}
		}
	}

	// The file's own row, else the graph's directory. A path with neither is not
	// matched against the listed areas: with the lists cut at 64, the longest
	// match can be an area around the right one.
	resolveAuthoritativeArea := func(p, graphArea string) string {
		switch {
		case p != "" && manifestFileArea[p] != "":
			return manifestFileArea[p]
		case graphArea != "":
			return graphArea
		case p != "":
			return path.Dir(p)
		}
		return ""
	}

	// nodeArea covers every node, not only files, because edges join symbols.
	nodeArea := make(map[string]string, len(g.Nodes))
	nodeIsTest := make(map[string]bool, len(g.Nodes))
	for _, n := range g.Nodes {
		p := normalize(n.Path)
		declaredGraphArea := normalize(n.Area)
		if declaredGraphArea != "" {
			m.vocab.declaredAreas++
		}
		area := resolveAuthoritativeArea(p, declaredGraphArea)
		if area != "" && declaredGraphArea == "" && manifest != nil {
			m.vocab.declaredAreas++
		}
		nodeArea[n.ID] = area
		if p != "" {
			if isTestPath(p) {
				nodeIsTest[n.ID] = true
			}
			// A file node is authoritative for its own path; a symbol node
			// only fills a gap, so a file's area is never overwritten by a
			// symbol that happens to sort later.
			if n.Kind == "file" || m.areaOf[p] == "" {
				m.areaOf[p] = area
			}
		}
	}
	for fp, area := range manifestFileArea {
		if m.areaOf[fp] == "" {
			m.areaOf[fp] = area
		}
	}

	m.areas = make(map[string]bool, len(m.areaOf))
	for _, area := range m.areaOf {
		if area == "" {
			continue
		}
		m.areas[area] = true
		if _, ok := m.layerOf[area]; !ok {
			m.layerOf[area] = InferLayer(area)
		}
	}
	for _, area := range declared {
		m.areas[area] = true
	}

	for _, e := range g.Edges {
		if !couplingKinds[e.Kind] {
			continue
		}
		if nodeIsTest[e.Source] || nodeIsTest[e.Target] {
			continue
		}
		from, okFrom := nodeArea[e.Source]
		to, okTo := nodeArea[e.Target]
		if !okFrom || !okTo || from == "" || to == "" || from == to {
			continue
		}
		if e.Confidence != ConfidenceExtracted {
			m.stats.AmbiguousSkipped++
			m.vocab.couplingRejected++
			if len(m.vocab.rejectedValues) < rejectedValueLimit {
				m.vocab.rejectedValues[e.Confidence] = true
			}
			continue
		}
		m.vocab.couplingRecognised++
		// Adjacency is symmetric. A reference in one direction is a coupling in
		// both, and the gate's question — "is this file near the plan" — does
		// not have a direction.
		m.link(from, to)
		m.link(to, from)
	}

	m.stats.Files = len(m.areaOf)
	m.stats.Areas = len(m.areas)
	m.stats.Edges = len(g.Edges)
	for area, neighbours := range m.adjacent {
		m.stats.Adjacencies += len(neighbours)
		// Ties are broken by name rather than by whichever key the runtime
		// handed over first. `adjacent` is a map, a tie is the ordinary case on
		// a repository whose areas are evenly coupled, and the effect was that
		// one artifact loaded twice in one process named two different areas as
		// its widest. WidestArea is read by an operator deciding whether the
		// neighbour rule is worth relying on; a name that changes under them
		// with nothing about the repository having changed is not a report.
		switch {
		case len(neighbours) > m.stats.MaxDegree:
		case len(neighbours) == m.stats.MaxDegree && m.stats.WidestArea != "" && area < m.stats.WidestArea:
		default:
			continue
		}
		m.stats.MaxDegree = len(neighbours)
		m.stats.WidestArea = area
	}
	return m
}

func (m *Map) link(from, to string) {
	if m.adjacent[from] == nil {
		m.adjacent[from] = map[string]bool{}
	}
	m.adjacent[from][to] = true
}

// AreaForPath returns the subsystem owning a path.
//
// An exact hit is preferred; otherwise the deepest ancestor directory that is an
// area answers, so a file created during this turn — which by definition is not
// in the index — still resolves to the area it was created in. Without that
// fallback the neighbour rung would degrade on precisely the writes it exists
// to judge. With a manifest applied this is DevMap's own rule, the longest area
// over every tier (resolved_area in rust/devmap-query/src/manifest.rs), asked of
// all the areas its files are in and not only of the ones it lists.
func (m *Map) AreaForPath(p string) (string, bool) {
	p = normalize(p)
	if p == "" {
		return "", false
	}
	if area, ok := m.areaOf[p]; ok {
		return area, true
	}
	for dir := path.Dir(p); dir != "." && dir != "/" && dir != ""; dir = path.Dir(dir) {
		if _, known := m.adjacent[dir]; known {
			return dir, true
		}
		// A directory that is some indexed file's area is a real area even if
		// nothing references it. This was a scan of every entry in areaOf, run
		// again at each level of the path; it is the same question asked of the
		// set build already had.
		if m.areas[dir] {
			return dir, true
		}
	}
	return "", false
}

// AreNeighbors reports whether two areas are coupled in the graph.
// NeighborsArePermissive reports whether this map's neighbour relation is wide
// enough that the scope rung is close to allowing everything.
//
// The computation already existed and was reachable only from `manvi map
// status`, which meant the condition was visible to an operator who thought to
// run a diagnostic and invisible in the decision it actually affects.
func (m *Map) NeighborsArePermissive() bool { return m.stats.Permissive() }

// AuxiliaryAreas returns the declared non-production auxiliary area prefixes
// from repo_map.json, kept separate from production subsystems.
func (m *Map) AuxiliaryAreas() []string {
	if len(m.declaredAuxiliary) == 0 {
		return nil
	}
	out := make([]string, len(m.declaredAuxiliary))
	copy(out, m.declaredAuxiliary)
	return out
}

// AuxiliaryCategory returns the category label for a declared auxiliary area
// (e.g. "benchmark", "hidden_config", "probe", "vendored", "fuzz", "test").
func (m *Map) AuxiliaryCategory(area string) (string, bool) {
	area = normalize(area)
	cat, ok := m.auxiliaryCategoryOf[area]
	return cat, ok
}

// IsAuxiliaryArea reports whether area is a declared non-production auxiliary area.
func (m *Map) IsAuxiliaryArea(area string) bool {
	area = normalize(area)
	for _, aux := range m.declaredAuxiliary {
		if aux == area {
			return true
		}
	}
	return false
}

func (m *Map) AreNeighbors(a, b string) bool {
	if a == "" || b == "" {
		return false
	}
	if a == b {
		return true
	}
	return m.adjacent[a][b]
}

// Areas lists every area the map knows, sorted, with how many files each holds.
//
// It exists so the harness can tell a model what the repository is made of
// instead of instructing it to go and find out. The instruction was already in
// the system prompt — "utilise the repository dev map for structured
// navigation" — while the map itself sat behind a tool group the model had to
// discover and activate first, and the guidance for using that group only
// appeared after it had. Supplying the shape up front costs a few dozen tokens
// and removes a round trip the model was paying for on every task.
//
// Counts travel with the names because an area's size is what makes the list
// navigable: "this repository has thirty areas" is trivia, and "policy holds
// nine files and llm holds forty" is a place to start.
func (m *Map) Areas() []AreaSummary {
	counts := make(map[string]int, len(m.adjacent))
	for _, area := range m.areaOf {
		counts[area]++
	}
	// An area with adjacency but no file of its own is still an area, and
	// dropping it here would make this disagree with AreNeighbors about what
	// exists — two answers to one question, which is the defect this package's
	// own doc comment is about.
	for area := range m.adjacent {
		if _, ok := counts[area]; !ok {
			counts[area] = 0
		}
	}
	out := make([]AreaSummary, 0, len(counts))
	for area, n := range counts {
		out = append(out, AreaSummary{Name: area, Files: n, Layer: m.LayerForArea(area)})
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].Files != out[j].Files {
			return out[i].Files > out[j].Files
		}
		return out[i].Name < out[j].Name
	})
	return out
}

// AreaSummary is one subsystem, its size, and its architectural layer.
type AreaSummary struct {
	Name  string `json:"name"`
	Files int    `json:"files"`
	Layer string `json:"layer,omitempty"`
}

// LayerForArea returns the architectural layer for a subsystem area.
func (m *Map) LayerForArea(area string) string {
	norm := normalize(area)
	if m != nil {
		if layer, ok := m.layerOf[norm]; ok && layer != "" {
			return layer
		}
	}
	return InferLayer(norm)
}

// SubsystemForPath resolves both the subsystem area and architectural layer for p.
func (m *Map) SubsystemForPath(p string) (area, layer string, ok bool) {
	if m == nil {
		return "", "", false
	}
	area, ok = m.AreaForPath(p)
	if !ok {
		return "", "", false
	}
	return area, m.LayerForArea(area), true
}

// InferLayer classifies a normalized subsystem area into a deterministic
// architectural layer.
func InferLayer(area string) string {
	norm := strings.ToLower(normalize(area))
	if norm == "" || norm == "." {
		return "root"
	}
	parts := strings.Split(norm, "/")
	has := func(candidates ...string) bool {
		for _, part := range parts {
			for _, c := range candidates {
				if part == c {
					return true
				}
			}
		}
		return false
	}
	switch {
	case has("test", "tests", "testdata", "benchmarks", "fixtures"):
		return "tests"
	case has("docs", "specs", "examples"):
		return "docs"
	case has("cmd", "cli", "bin", "devmap-cli"):
		return "cli"
	case has("verify", "prgate", "prgateapp", "dc-verify", "dc-evidence", "stopgate"):
		return "verification"
	case has("policy", "gate", "grants", "flags", "gating", "gatescfg", "fnmatch", "gussetfn", "gusset-engine"):
		return "policy"
	case has("repomap", "devmap", "devmap-extract", "devmap-resolve", "devmap-analyze", "devmap-query", "devmap-serve"):
		return "analysis"
	case has("store", "dc-store", "devmap-store"):
		return "storage"
	case has("devcouncil", "go_orchestrator", "workflow", "scheduler", "mcp", "spec", "agents"):
		return "orchestration"
	default:
		return "core"
	}
}

// Neighbours lists an area's neighbours, sorted, for reporting.
func (m *Map) Neighbours(area string) []string {
	out := make([]string, 0, len(m.adjacent[area]))
	for n := range m.adjacent[area] {
		out = append(out, n)
	}
	sort.Strings(out)
	return out
}

// rejectedValueLimit bounds how many distinct unrecognised confidence values
// one map retains. The values come from another repository's output and the set
// is only ever used to name what was not understood.
const rejectedValueLimit = 8

// Provenance returns what the artifact said about the run that produced it.
//
// The one pointer in it is copied out rather than shared. A caller holding a
// value type does not expect writing through it to change what the next caller
// reads, and a count that could be edited after the fact is not provenance.
func (m *Map) Provenance() Provenance {
	out := m.prov
	if m.prov.DistinctOrphanEndpoints != nil {
		distinct := *m.prov.DistinctOrphanEndpoints
		out.DistinctOrphanEndpoints = &distinct
	}
	if m.prov.InventoryCappedFrom != nil {
		capped := *m.prov.InventoryCappedFrom
		out.InventoryCappedFrom = &capped
	}
	return out
}

// Degraded names, one line each, the ways this map is less than it appears.
//
// Every entry here describes a map that loaded cleanly. That is the whole
// point: a graph that fails to parse announces itself, and the dangerous
// artifact is the one that parses into a confident, smaller answer.
func (m *Map) Degraded() []string {
	var out []string

	// The schema check, in the three answers it has to keep apart.
	//
	// The guard here used to be `!= 0 && != SupportedSchema`, which meant a
	// document that declared nothing produced the same verdict as one declaring
	// the supported version: silence. Absent is neither. It is the field that
	// fixes what every other field in the file means, and a build that cannot
	// establish it is reading areas, kinds and confidences on an assumption.
	//
	// The two mismatches are also not one failure, and the direction is the
	// operator's remedy. Reading an older graph, this build looks for fields
	// that had not been written yet and finds them absent — the map is short.
	// Reading a newer one, the fields are there and this build's understanding
	// of them is the stale half: a value it matches on by name may have been
	// split or given a meaning it no longer has, and the map is then
	// confidently wrong rather than visibly incomplete.
	switch {
	case !m.prov.SchemaDeclared:
		out = append(out, fmt.Sprintf(
			"the code graph declares no schema version and this build reads %d, so nothing "+
				"establishes that its areas, kinds and confidences mean what this build takes "+
				"them to mean; every answer below rests on that assumption", SupportedSchema))
	case m.prov.SchemaVersion < SupportedSchema:
		out = append(out, fmt.Sprintf(
			"the code graph declares schema version %d, older than the %d this build reads; "+
				"fields added since are absent from it, and an area or coupling this build "+
				"cannot see is indistinguishable from one that does not exist — rewrite the "+
				"artifact with `manvi map build`",
			m.prov.SchemaVersion, SupportedSchema))
	case m.prov.SchemaVersion > SupportedSchema:
		out = append(out, fmt.Sprintf(
			"the code graph declares schema version %d, newer than the %d this build reads; "+
				"this build is behind its producer, so a field it still matches by name may "+
				"have been renamed, split or given another meaning, and the map would be "+
				"wrong rather than short — rebuild the harness against the current producer",
			m.prov.SchemaVersion, SupportedSchema))
	}
	if status := m.prov.AnalysisStatus; status != "" && status != "ok" {
		out = append(out, fmt.Sprintf(
			"the analysis that wrote this graph reported status %q, so it describes as much of "+
				"the repository as that run got through", status))
	}
	if m.vocab.declaredAreas == 0 && m.prov.Nodes > 0 {
		out = append(out, fmt.Sprintf(
			"not one of the %d node(s) declared an area, so every subsystem here is this build's "+
				"own fallback to the containing directory rather than the producer's grouping",
			m.prov.Nodes))
	}
	// The vocabulary check. Rejecting some coupling edges is ordinary — the
	// analyser could not resolve them. Rejecting every single one, when there
	// were some to resolve, means the word this build matches on has moved.
	if m.vocab.couplingRecognised == 0 && m.vocab.couplingRejected > 0 {
		out = append(out, fmt.Sprintf(
			"all %d coupling edge(s) were rejected as unresolved and none carried %q, so this "+
				"map's empty adjacency is a vocabulary this build no longer reads rather than a "+
				"repository with no coupling; the value(s) seen were %s",
			m.vocab.couplingRejected, ConfidenceExtracted, m.rejected()))
	}
	if m.prov.OrphanEndpoints > 0 {
		line := fmt.Sprintf(
			"%d edge(s) in the graph name an endpoint that is not a node in it; each is a "+
				"coupling this map cannot place, so two areas it joins are not neighbours here",
			m.prov.OrphanEndpoints)
		// The distinct count sharpens that into a diagnosis, and is appended
		// only when the producer gave it: a build reading an artifact from
		// before the key existed decodes nothing, and reporting that as zero
		// would state something impossible about the edges just counted.
		if n := m.prov.DistinctOrphanEndpoints; n != nil {
			line += fmt.Sprintf(", between them naming %d distinct missing identit(y/ies) — "+
				"many means files the index never read, few means a symbol the extractor "+
				"failed on", *n)
		}
		out = append(out, line)
	}
	// What the producer discarded before it wrote. These were decoded and one
	// of them was never read at all, which made them provenance nobody could
	// act on. A duplicate node id is two nodes claiming one identity, resolved
	// by keeping one of them — and whichever it was, its area is the area this
	// map now answers with for that symbol. That is the same class of fact as
	// an orphan endpoint: something the map cannot see, reported so its absence
	// is not read as evidence.
	if dropped := m.prov.DuplicateNodeIDsDropped; dropped > 0 {
		out = append(out, fmt.Sprintf(
			"the producer dropped %d node(s) whose ids duplicated another's, so for each of "+
				"them this map answers with the area of whichever one it kept", dropped))
	}
	if dropped := m.prov.DuplicateEdgesDropped; dropped > 0 {
		out = append(out, fmt.Sprintf(
			"the producer dropped %d duplicate edge(s) before writing, so the edge count here "+
				"is of distinct relations rather than of everything the analysis found", dropped))
	}
	if m.prov.InventoryCappedFrom != nil {
		out = append(out, fmt.Sprintf(
			"the freshness inventory was capped (inventory_capped_from %d), so this artifact is "+
				"never fresh and cannot prove the working tree matches the index",
			*m.prov.InventoryCappedFrom))
	}
	if (m.prov.IndexedHash != "") != (m.prov.ContentFingerprint != "") {
		out = append(out,
			"the artifact carries a partial freshness stamp (only one of indexed_hash and "+
				"content_fingerprint is set), so freshness is mismatched and unverified")
	}
	if m.prov.ContentFingerprint != "" && !strings.Contains(m.prov.ContentFingerprint, ":") {
		out = append(out, fmt.Sprintf(
			"the artifact's content_fingerprint %q has no scheme prefix, so its digest format is "+
				"mismatched or unrecognised",
			m.prov.ContentFingerprint))
	}
	if m.prov.IndexedHash != "" {
		if reason, ok := m.stampUnavailable["indexed_hash"]; ok && reason != "" {
			out = append(out, fmt.Sprintf(
				"the artifact carries indexed_hash while meta.devmap_rust.unavailable marks it unavailable (%s)",
				reason))
		}
	}
	if m.prov.ContentFingerprint != "" {
		if reason, ok := m.stampUnavailable["content_fingerprint"]; ok && reason != "" {
			out = append(out, fmt.Sprintf(
				"the artifact carries content_fingerprint while meta.devmap_rust.unavailable marks it unavailable (%s)",
				reason))
		}
	}
	out = append(out, m.manifestDegraded...)
	return out
}

// rejected renders the unrecognised confidence values, sorted so the message is
// stable across runs.
func (m *Map) rejected() string {
	out := make([]string, 0, len(m.vocab.rejectedValues))
	for v := range m.vocab.rejectedValues {
		out = append(out, strconv.Quote(v))
	}
	sort.Strings(out)
	return strings.Join(out, ", ")
}

// DisagreementsWith compares this artifact's provenance against the index it
// should have been derived from.
//
// This is checkAgainstIndex's argument moved to the artifact. A build already
// verifies that the graph it analysed is the graph it stored; nothing verified
// that the *file the gate reads* came from that same generation. It is a
// separate file with its own lifetime: `devmap build` advances the index and
// writes no artifact, a manifest that fails after a successful build leaves the
// previous one in place, and either way the next session loads it without
// complaint. On this repository the index stood at generation 4 while the
// artifact carried generation 2, and both were reported as one healthy map.
//
// Either argument may be zero when the caller could not read that half of the
// index. A comparison that cannot run is reported as one that did not run, not
// omitted: this function's whole purpose is to be the second opinion on an
// artifact that looks healthy, and an empty answer is what every caller reads
// as "checked, and they agree". That is the same failure the unstamped branch
// below already refuses to make, at the other end of the same comparison — the
// artifact could not account for itself there, and here the index could not.
func (m *Map) DisagreementsWith(indexGeneration, indexNodes int) []string {
	var out []string
	if !m.prov.Stamped {
		return []string{fmt.Sprintf(
			"the code graph carries no generation stamp, so whether it was derived from the "+
				"index now at generation %d is unverified; the scope rung is deciding from a "+
				"file of unknown age", indexGeneration)}
	}
	switch {
	case indexGeneration <= 0:
		out = append(out, fmt.Sprintf(
			"the index reported no generation, so whether the code graph written from "+
				"generation %d is the current one is unverified; the scope rung is deciding "+
				"from a file that could not be compared with anything",
			m.prov.GenerationID))
	case m.prov.GenerationID != indexGeneration:
		out = append(out, fmt.Sprintf(
			"the code graph was written from generation %d and the index now stands at %d, so "+
				"the scope rung is deciding from a snapshot the navigation tools have already "+
				"moved past — run `manvi map build` to rewrite it",
			m.prov.GenerationID, indexGeneration))
	}
	// A second, independent signal, and the reason the generation check is not
	// on its own: an artifact stamped with the right generation but holding a
	// different number of nodes was not written from it whatever it claims.
	// The producer's own dropped-duplicate count is subtracted rather than
	// tolerated, so the comparison stays exact.
	if indexNodes <= 0 {
		out = append(out, fmt.Sprintf(
			"the index reported no node count, so whether the %d node(s) in the code graph "+
				"are the ones it holds is unverified; the generation stamp alone cannot "+
				"establish it, which is why there are two checks here",
			m.prov.Nodes))
		return out
	}
	//
	// The index counts symbols; the artifact also holds one node per declared
	// HTTP route, which the index does not count. So the comparison is symbols
	// with symbols: the artifact's nodes less its route nodes, against the
	// index's symbols less the symbol ids the producer dropped. A producer
	// that predates the route counts is compared as before.
	routes, contracts, routeDrops := 0, 0, 0
	if m.prov.RouteNodes != nil {
		routes = *m.prov.RouteNodes
	}
	if m.prov.ContractNodes != nil {
		contracts = *m.prov.ContractNodes
	}
	if m.prov.DuplicateRouteIDsDropped != nil {
		routeDrops = *m.prov.DuplicateRouteIDsDropped
	}
	symbolDrops := m.prov.DuplicateNodeIDsDropped - routeDrops
	expected := indexNodes - symbolDrops
	if got := m.prov.Nodes - routes - contracts; got != expected {
		if routes > 0 {
			out = append(out, fmt.Sprintf(
				"the code graph holds %d symbol node(s) (%d nodes less %d route nodes) and "+
					"the index reports %d (less %d dropped as duplicates), so the two do not "+
					"describe the same tree",
				got, m.prov.Nodes, routes, indexNodes, symbolDrops))
		} else {
			out = append(out, fmt.Sprintf(
				"the code graph holds %d node(s) and the index reports %d (less %d dropped as "+
					"duplicates), so the two do not describe the same tree",
				m.prov.Nodes, indexNodes, symbolDrops))
		}
	}
	return out
}

// ErrNotBuilt reports that no artifact exists yet.
var ErrNotBuilt = errors.New("repomap: no code graph artifact")

// ErrUnvouched reports a code graph that nothing shows to be the one this checkout's own
// DevMap store wrote. See LoadForRootContext.
var ErrUnvouched = errors.New("repomap: the code graph is not shown to be this checkout's own, so it is not used")

// LoadIfPresent returns a map, or nil with no error when the artifact is
// absent.
//
// Nil is meaningful downstream: the policy layer takes a nil SubsystemMap and
// records `repo_map.unavailable` on every decision that would have consulted
// it. That is the honest outcome for a repository whose index has not been
// built, and it is why this returns nil rather than an empty map that would
// answer "no" confidently.
func LoadIfPresent(graphPath string) (*Map, error) {
	if _, err := os.Stat(graphPath); err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	return Load(graphPath)
}

func normalize(p string) string {
	p = strings.ReplaceAll(strings.TrimSpace(p), `\`, "/")
	p = strings.TrimPrefix(p, "./")
	return strings.TrimSuffix(p, "/")
}
