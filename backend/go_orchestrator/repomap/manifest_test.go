package repomap

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// The pair every case below starts from: svc/a and svc/b are two directories the
// graph does not couple, and one subsystem the manifest declares. Whether b has
// a's area is therefore whether the manifest was applied.
const (
	pairGraph = `{
		"schema_version": 2, "generated_head": "unavailable",
		"indexed_hash": "h3", "content_fingerprint": "c3:f3",
		"meta": {"devmap_rust": {"generation_id": 3, "analysis_status": "ok"}},
		"nodes": [
			{"id": "a", "kind": "file", "path": "svc/a/a.go", "area": "svc/a"},
			{"id": "b", "kind": "file", "path": "svc/b/b.go", "area": "svc/b"}
		],
		"edges": []
	}`
	pairManifest = `{
		"map_engine": "devmap-rust", "generated_head": "unavailable",
		"indexed_hash": "h3", "content_fingerprint": "c3:f3",
		"freshness": {"generation_id": 3, "pending_count": 0},
		"subsystems": [{"area": "svc", "layer": "domain"}],
		"files": [{"path": "svc/a/a.go", "area": "svc"}, {"path": "svc/b/b.go", "area": "svc"}]
	}`
)

var unchecked = checks{manifest: func(pair) error { return nil }}

// loadPair is LoadForRoot for a pair written by hand, which has no store DevMap
// could be asked about: only the two files are judged. What DevMap is asked has tests
// of its own, over a real build.
func loadPair(root string) (*Map, error) {
	return loadForRoot(root, MaxGraphBytes, unchecked)
}

// loadPatiently is LoadForRoot with room for a machine that is slow to start a
// devmap, for tests that are about what it answers.
func loadPatiently(t *testing.T, root string) (*Map, error) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 2*time.Minute)
	defer cancel()
	return LoadForRootContext(ctx, root, nil)
}

// pairRoot is a directory that is not a git repository, holding the pair where
// DevMap writes it.
func pairRoot(t *testing.T) string {
	t.Helper()
	t.Setenv(DevmapHomeEnv, "")
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".devmap", "graph"), 0o755); err != nil {
		t.Fatal(err)
	}
	writeText(t, filepath.Join(root, ".devmap", "graph", "code_graph.json"), pairGraph)
	writeText(t, filepath.Join(root, ".devmap", "repo_map.json"), pairManifest)
	return root
}

func writeText(t *testing.T, path, text string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

// edited returns doc with the value at a dotted path replaced, or removed when
// value is nil.
func edited(t *testing.T, doc, path string, value any) string {
	t.Helper()
	var root map[string]any
	if err := json.Unmarshal([]byte(doc), &root); err != nil {
		t.Fatal(err)
	}
	keys := strings.Split(path, ".")
	at := root
	for _, k := range keys[:len(keys)-1] {
		next, ok := at[k].(map[string]any)
		if !ok {
			next = map[string]any{}
			at[k] = next
		}
		at = next
	}
	if last := keys[len(keys)-1]; value == nil {
		delete(at, last)
	} else {
		at[last] = value
	}
	raw, err := json.Marshal(root)
	if err != nil {
		t.Fatal(err)
	}
	return string(raw)
}

func applied(t *testing.T, m *Map) bool {
	t.Helper()
	a, okA := m.AreaForPath("svc/a/a.go")
	b, okB := m.AreaForPath("svc/b/b.go")
	if !okA || !okB {
		t.Fatalf("the map does not know its own files: a=%q %v b=%q %v", a, okA, b, okB)
	}
	return a == b
}

func TestLoadForRootAppliesAManifestFromTheGraphsBuild(t *testing.T) {
	m, err := loadPair(pairRoot(t))
	if err != nil {
		t.Fatal(err)
	}
	if !applied(t, m) {
		t.Fatalf("the declared subsystem was not applied: %v", m.Degraded())
	}
	if len(m.Degraded()) != 0 {
		t.Fatalf("a clean pair is reported degraded: %v", m.Degraded())
	}
}

func TestLoadForRootWithholdsAManifestThatDoesNotMatch(t *testing.T) {
	for _, tc := range []struct {
		name            string
		graph, manifest string
		want            string
	}{
		{"older generation", "", edited(t, pairManifest, "freshness.generation_id", 2), "from generation 2 and the code graph from 3"},
		{"newer generation", "", edited(t, pairManifest, "freshness.generation_id", 4), "from generation 4 and the code graph from 3"},
		{"no generation", "", edited(t, pairManifest, "freshness", nil), "generation 0 and the code graph 3"},
		{"graph without a generation", edited(t, pairGraph, "meta", nil), "", "generation 3 and the code graph 0"},
		{"neither has a generation", edited(t, pairGraph, "meta", nil), edited(t, pairManifest, "freshness", nil), "generation 0 and the code graph 0"},
		{"same number from another store", "", edited(t, pairManifest, "content_fingerprint", "c3:other"), `"c3:other" is not the code graph's "c3:f3"`},
		{"another file list", "", edited(t, pairManifest, "indexed_hash", "other"), `"other" is not the code graph's "h3"`},
		{"no digests in either", edited(t, edited(t, pairGraph, "indexed_hash", nil), "content_fingerprint", nil),
			edited(t, edited(t, pairManifest, "indexed_hash", nil), "content_fingerprint", nil), "carries no indexed_hash"},
		{"files pending", "", edited(t, pairManifest, "freshness.pending_count", 2), "2 pending file(s)"},
		{"capped inventory", "", edited(t, pairManifest, "meta.devmap_rust.inventory_capped_from", 9), "never fresh"},
		{"another tool's repo_map.json", "", edited(t, pairManifest, "map_engine", "python"), `map_engine is "python"`},
		{"a file it gives no area", "", edited(t, pairManifest, "files", []any{map[string]any{"path": "svc/a/a.go", "area": "svc"}, map[string]any{"path": "svc/b/b.go"}}),
			"which area 1 of the code graph's files are in (svc/b/b.go is one)"},
		{"no files", "", edited(t, pairManifest, "files", nil), "which area 2 of the code graph's files are in (svc/a/a.go is one)"},
		{"empty object", "", `{}`, "map_engine"},
		{"null", "", `null`, "map_engine"},
		{"an array", "", `[]`, "not a valid repo_map manifest"},
		{"wrong types", "", edited(t, pairManifest, "subsystems", "svc"), "not a valid repo_map manifest"},
		{"empty file", "", " ", "not a valid repo_map manifest"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := pairRoot(t)
			if tc.graph != "" {
				writeText(t, CodeGraphPath(root), tc.graph)
			}
			if tc.manifest != "" {
				writeText(t, RepoMapPath(root), tc.manifest)
			}
			m, err := loadPair(root)
			if err != nil {
				t.Fatalf("a bad manifest took the graph's own map away: %v", err)
			}
			if applied(t, m) {
				t.Error("the declared subsystem was applied")
			}
			mentions(t, "the withheld manifest", m.Degraded(), "were not applied", tc.want)
		})
	}
}

// DevMap lists at most 64 areas of each kind and puts every file in one, listed
// or not. The row decides, for the file itself and for a new one beside it.
func TestLoadForRootPlacesFilesByTheirRowsAndNotByTheListedAreas(t *testing.T) {
	root := pairRoot(t)
	// svc is listed, svc/b is an area the list left out, and svc/a an auxiliary one.
	writeText(t, RepoMapPath(root), edited(t, edited(t, pairManifest,
		"auxiliary_areas", []any{map[string]any{"area": "svc/a", "category": "fuzz"}}),
		"files", []any{map[string]any{"path": "svc/a/a.go", "area": "svc/a"}, map[string]any{"path": "svc/b/b.go", "area": "svc/b"}}))
	m, err := loadPair(root)
	if err != nil {
		t.Fatal(err)
	}
	for path, want := range map[string]string{
		"svc/a/a.go": "svc/a", "svc/a/sub/new.go": "svc/a",
		"svc/b/b.go": "svc/b", "svc/b/sub/new.go": "svc/b",
		"svc/c/new.go": "svc",
	} {
		if got, _ := m.AreaForPath(path); got != want {
			t.Errorf("AreaForPath(%s) = %q, want %q", path, got, want)
		}
	}
	if len(m.Degraded()) != 0 {
		t.Errorf("degraded: %v", m.Degraded())
	}
}

// The two places a manifest is not: beside the graph, where this package used to
// look and no producer ever wrote, and nowhere.
func TestLoadForRootReadsTheManifestOnlyFromItsOwnPlace(t *testing.T) {
	root := pairRoot(t)
	if err := os.Rename(RepoMapPath(root), filepath.Join(root, ".devmap", "graph", "repo_map.json")); err != nil {
		t.Fatal(err)
	}
	m, err := loadPair(root)
	if err != nil {
		t.Fatal(err)
	}
	if applied(t, m) {
		t.Error("a repo_map.json beside the graph was applied")
	}
	mentions(t, "the missing manifest", m.Degraded(), "there is no manifest at", RepoMapPath(root))
}

// The size bound itself is older than the manifest's real location; what is kept
// here is that crossing it costs the declared subsystems and not the map.
func TestLoadForRootBoundsTheManifest(t *testing.T) {
	root := pairRoot(t)
	max := int64(len(pairGraph))
	writeText(t, RepoMapPath(root), pairManifest+strings.Repeat(" ", len(pairGraph)))
	m, err := loadForRoot(root, max, unchecked)
	if err != nil {
		t.Fatal(err)
	}
	if applied(t, m) {
		t.Error("an oversized manifest was applied")
	}
	mentions(t, "the oversized manifest", m.Degraded(), "byte bound")
}

func TestLoadForRootDoesNotFollowAManifestLink(t *testing.T) {
	for name, target := range map[string]string{"to a real manifest": pairManifest, "dangling": ""} {
		t.Run(name, func(t *testing.T) {
			root := pairRoot(t)
			outside := filepath.Join(t.TempDir(), "elsewhere.json")
			if target != "" {
				writeText(t, outside, target)
			}
			if err := os.Remove(RepoMapPath(root)); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(outside, RepoMapPath(root)); err != nil {
				t.Skipf("symbolic links are not available here: %v", err)
			}
			m, err := loadPair(root)
			if err != nil {
				t.Fatal(err)
			}
			if applied(t, m) {
				t.Error("a manifest behind a symbolic link was applied")
			}
			mentions(t, "the linked manifest", m.Degraded(), "is a symbolic link")
		})
	}
}

func TestLoadForRootDoesNotReadAManifestWithASecondName(t *testing.T) {
	root := pairRoot(t)
	if _, err := os.Lstat(RepoMapPath(root)); err != nil {
		t.Fatalf("the fixture has no manifest to link: %v", err)
	}
	if err := os.Link(RepoMapPath(root), filepath.Join(t.TempDir(), "map.json")); err != nil {
		t.Skipf("hard links are not available here: %v", err)
	}
	m, err := loadPair(root)
	if err != nil {
		t.Fatal(err)
	}
	if applied(t, m) {
		t.Error("a manifest with a second name was applied")
	}
	mentions(t, "the hard-linked manifest", m.Degraded(), "has 2 names")
}

// Two files that agree with each other prove nothing about the tree: this pair
// has no store behind it, and LoadForRoot must not take it on its word.
func TestLoadForRootDoesNotBelieveAPairNoStoreVouchesFor(t *testing.T) {
	root := pairRoot(t)
	t.Setenv("DEVMAP_BIN", testsupport.Devmap(t))
	m, err := loadPatiently(t, root)
	if err != nil {
		t.Fatal(err)
	}
	if applied(t, m) {
		t.Error("a hand-written pair was applied")
	}
	mentions(t, "the unvouched pair", m.Degraded(), "stale or unverified", "devmap status")
}

// A map that judges an agent is not built from a graph nothing vouches for, wherever
// what is wrong with it shows: before DevMap is asked, or in what it says.
func TestLoadForRootContextWantsAGraphThatIsVouchedFor(t *testing.T) {
	never := func(string) bool { return false }
	for _, tc := range []struct {
		name     string
		spoil    func(t *testing.T, graph string)
		mayWrite func(string) bool
		want     string
		vouching bool
	}{
		{"no store", func(*testing.T, string) {}, never, "devmap status", true},
		{"no manifest either", func(t *testing.T, graph string) {
			if err := os.Remove(filepath.Join(filepath.Dir(filepath.Dir(graph)), "repo_map.json")); err != nil {
				t.Fatal(err)
			}
		}, never, "devmap status", true},
		{"the agent could write it", func(*testing.T, string) {},
			func(path string) bool { return filepath.Base(path) == "code_graph.json" }, "code_graph.json is not a protected path", true},
		{"the agent could write the record of it", func(*testing.T, string) {},
			func(path string) bool { return strings.HasSuffix(path, ".artifacts.json") }, ".artifacts.json is not a protected path", true},
		{"a second name", func(t *testing.T, graph string) {
			if err := os.Link(graph, filepath.Join(t.TempDir(), "graph.json")); err != nil {
				t.Skipf("hard links are not available here: %v", err)
			}
		}, never, "has 2 names", false},
		{"a symbolic link", func(t *testing.T, graph string) {
			outside := filepath.Join(t.TempDir(), "graph.json")
			if err := os.Rename(graph, outside); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(outside, graph); err != nil {
				t.Skipf("symbolic links are not available here: %v", err)
			}
		}, never, "is a symbolic link", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := pairRoot(t)
			t.Setenv("DEVMAP_BIN", testsupport.Devmap(t))
			tc.spoil(t, CodeGraphPath(root))
			if m, err := LoadForRoot(root); err != nil || m == nil {
				t.Fatalf("control: for a label the graph is used whoever wrote it: map %v err %v", m, err)
			}
			ctx, cancel := context.WithTimeout(t.Context(), 2*time.Minute)
			defer cancel()
			m, err := LoadForRootContext(ctx, root, tc.mayWrite)
			if m != nil || err == nil || !strings.Contains(err.Error(), tc.want) || errors.Is(err, ErrUnvouched) != tc.vouching {
				t.Errorf("map %v err %v, want no map and an error that says %q", m, err, tc.want)
			}
		})
	}
}

// A partial analysis is the producer's report about a graph this package uses
// anyway, so the subsystems stay and the report is passed on.
func TestLoadForRootReportsADegradedManifestItApplies(t *testing.T) {
	root := pairRoot(t)
	writeText(t, RepoMapPath(root), edited(t, edited(t, pairManifest, "graph_degraded", true), "graph_degraded_reason", "partial: 3 files"))
	m, err := loadPair(root)
	if err != nil {
		t.Fatal(err)
	}
	if !applied(t, m) {
		t.Errorf("a partial analysis withheld the manifest: %v", m.Degraded())
	}
	mentions(t, "the degraded manifest", m.Degraded(), "repo map graph is degraded", "partial: 3 files")
}

func TestLoadForRootWithoutACodeGraph(t *testing.T) {
	root := pairRoot(t)
	if err := os.Remove(CodeGraphPath(root)); err != nil {
		t.Fatal(err)
	}
	m, err := loadPair(root)
	if m != nil || !errors.Is(err, ErrNotBuilt) {
		t.Fatalf("manifest and no graph: map %v err %v, want no map and ErrNotBuilt", m, err)
	}
	for _, want := range []string{CodeGraphPath(root), RepoMapPath(root)} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("%q does not name %s", err, want)
		}
	}
	if err := os.Remove(RepoMapPath(root)); err != nil {
		t.Fatal(err)
	}
	if m, err := loadPair(root); m != nil || err != nil {
		t.Fatalf("nothing built: map %v err %v, want neither", m, err)
	}
}

// Load and LoadIfPresent take a graph's path and answer from that file. Hosts
// that pin this module call them for their own gates, so a manifest must not
// change what they return.
func TestLoadReadsOnlyTheGraph(t *testing.T) {
	root := pairRoot(t)
	for name, load := range map[string]func(string) (*Map, error){"Load": Load, "LoadIfPresent": LoadIfPresent} {
		writeText(t, filepath.Join(filepath.Dir(CodeGraphPath(root)), "repo_map.json"), pairManifest)
		m, err := load(CodeGraphPath(root))
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if applied(t, m) || len(m.Degraded()) != 0 {
			t.Errorf("%s read a manifest nobody named: %v", name, m.Degraded())
		}
	}
}

func TestLoadWithManifestRefusesWhatItCannotUse(t *testing.T) {
	root := pairRoot(t)
	graph, manifest := CodeGraphPath(root), RepoMapPath(root)
	if m, err := LoadWithManifest(graph, manifest); err != nil || !applied(t, m) {
		t.Fatalf("a matching pair: %v", err)
	}
	writeText(t, manifest, edited(t, pairManifest, "freshness.generation_id", 2))
	if m, err := LoadWithManifest(graph, manifest); err == nil || !strings.Contains(err.Error(), "was not written with") {
		t.Errorf("a pair from two builds: map %v err %v", m, err)
	}
	if err := os.Remove(manifest); err != nil {
		t.Fatal(err)
	}
	if m, err := LoadWithManifest(graph, manifest); !errors.Is(err, fs.ErrNotExist) {
		t.Errorf("a missing manifest: map %v err %v", m, err)
	}
}
