package repomap

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestProvenanceDecodesFreshnessStampAndDegradesOnCappedInventory(t *testing.T) {
	capped := 42
	doc := map[string]any{
		"schema_version":      SupportedSchema,
		"generated_head":      "abc123def456",
		"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
		"content_fingerprint": "c2:fedcba9876543210fedcba9876543210fedcba98",
		"nodes":               oneNode(),
		"edges":               []any{},
		"meta": map[string]any{
			"map_engine": "devmap-rust",
			"devmap_rust": map[string]any{
				"generation_id":         12,
				"analysis_status":       "ok",
				"inventory_capped_from": capped,
			},
		},
	}

	// Both verbose and compact encodings must preserve the stamp and report the cap.
	verbosePath := writeGraph(t, doc)
	m, err := Load(verbosePath)
	if err != nil {
		t.Fatal(err)
	}
	p := m.Provenance()
	if p.GeneratedHead != "abc123def456" {
		t.Fatalf("GeneratedHead = %q, want abc123def456", p.GeneratedHead)
	}
	if p.IndexedHash != "0123456789abcdef0123456789abcdef01234567" {
		t.Fatalf("IndexedHash = %q", p.IndexedHash)
	}
	if p.ContentFingerprint != "c2:fedcba9876543210fedcba9876543210fedcba98" {
		t.Fatalf("ContentFingerprint = %q", p.ContentFingerprint)
	}
	if p.InventoryCappedFrom == nil || *p.InventoryCappedFrom != capped {
		t.Fatalf("InventoryCappedFrom = %v, want %d", p.InventoryCappedFrom, capped)
	}
	degraded := m.Degraded()
	mentions(t, "capped code graph", degraded, "inventory_capped_from", "42", "never fresh")
}

func TestArtifactStampAndRepoMapRejectCappedInventoryAsNeverFresh(t *testing.T) {
	dir := t.TempDir()
	stampPath := filepath.Join(dir, "devmap.sqlite.artifacts.json")
	stampDoc := map[string]any{
		"version":        3,
		"writer":         "/usr/local/bin/devmap:100:1",
		"map_engine":     "devmap-rust",
		"generated_head": "deadbeef",
		"inputs": map[string]any{
			"generation_id":         7,
			"generated_head":        "deadbeef",
			"indexed_hash":          "0123456789abcdef0123456789abcdef01234567",
			"content_fingerprint":   "c2:0123456789abcdef0123456789abcdef01234567",
			"inventory_capped_from": 50001,
		},
		"outputs": []map[string]any{
			{
				"role":          "repo_map",
				"path":          filepath.Join(dir, "repo_map.json"),
				"len":           10,
				"mtime_ns":      1,
				"ino":           1,
				"ctime_ns":      1,
				"generation_id": 7,
			},
		},
	}
	raw, err := json.Marshal(stampDoc)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(stampPath, raw, 0o644); err != nil {
		t.Fatal(err)
	}
	stamp, err := ReadArtifactStamp(stampPath)
	if err != nil {
		t.Fatalf("ReadArtifactStamp: %v", err)
	}
	if stamp.InventoryCappedFrom == nil || *stamp.InventoryCappedFrom != 50001 {
		t.Fatalf("InventoryCappedFrom = %v, want 50001", stamp.InventoryCappedFrom)
	}
	if stamp.IsFreshFor(7) {
		t.Fatal("a stamp built from a capped inventory must never be reported fresh")
	}
	reasons := stamp.Validate(7)
	mentions(t, "capped artifact stamp", reasons, "inventory_capped_from", "50001")

	repoMapPath := filepath.Join(dir, "repo_map.json")
	repoMapDoc := map[string]any{
		"map_engine":          "devmap-rust",
		"generated_head":      "deadbeef",
		"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
		"content_fingerprint": "c2:0123456789abcdef0123456789abcdef01234567",
		"freshness": map[string]any{
			"head_sha":      "deadbeef",
			"generation_id": 7,
			"pending_count": 0,
			"stamped": map[string]any{
				"generated_head":        "deadbeef",
				"indexed_hash":          "0123456789abcdef0123456789abcdef01234567",
				"content_fingerprint":   "c2:0123456789abcdef0123456789abcdef01234567",
				"inventory_capped_from": 50001,
			},
		},
		"meta": map[string]any{
			"devmap_rust": map[string]any{
				"inventory_capped_from": 50001,
			},
		},
	}
	mapRaw, _ := json.Marshal(repoMapDoc)
	if err := os.WriteFile(repoMapPath, mapRaw, 0o644); err != nil {
		t.Fatal(err)
	}
	rmStamp, err := ReadRepoMapStamp(repoMapPath)
	if err != nil {
		t.Fatalf("ReadRepoMapStamp: %v", err)
	}
	if rmStamp.InventoryCappedFrom == nil || *rmStamp.InventoryCappedFrom != 50001 {
		t.Fatalf("repo_map InventoryCappedFrom = %v, want 50001", rmStamp.InventoryCappedFrom)
	}
	if rmStamp.IsFreshFor(7) {
		t.Fatal("a repo_map stamp built from a capped inventory must never be fresh")
	}
	if got := strings.Join(rmStamp.Validate(7), " "); !strings.Contains(got, "inventory_capped_from") {
		t.Fatalf("repo_map validation must report inventory_capped_from, got %q", got)
	}
}

func TestCompactGraphPreservesFreshnessAndUncappedStampValidatesCleanly(t *testing.T) {
	dir := t.TempDir()
	compactDoc := map[string]any{
		"schema_version":      SupportedSchema,
		"encoding":            CompactEncoding,
		"strings":             []string{"n1", "function", "src/a.py", "src", "c0"},
		"interned_tables":     []string{"nodes"},
		"verbatim_tables":     []string{"edges"},
		"generated_head":      "deadbeefcafe",
		"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
		"content_fingerprint": "c2:0123456789abcdef0123456789abcdef01234567",
		"nodes": map[string]any{
			"fields": [][]string{
				{"id", "s"},
				{"kind", "s"},
				{"path", "s"},
				{"area", "s"},
				{"community", "s"},
			},
			"rows": [][]any{
				{0, 1, 2, 3, 4},
			},
		},
		"edges": []any{},
		"meta": map[string]any{
			"map_engine": "devmap-rust",
			"devmap_rust": map[string]any{
				"generation_id":         9,
				"analysis_status":       "ok",
				"inventory_capped_from": 120,
			},
		},
	}
	compactPath := writeGraph(t, compactDoc)
	m, err := Load(compactPath)
	if err != nil {
		t.Fatal(err)
	}
	p := m.Provenance()
	if p.GeneratedHead != "deadbeefcafe" || p.IndexedHash == "" || p.ContentFingerprint == "" {
		t.Fatalf("compact provenance dropped freshness stamp: %+v", p)
	}
	if p.InventoryCappedFrom == nil || *p.InventoryCappedFrom != 120 {
		t.Fatalf("compact InventoryCappedFrom = %v, want 120", p.InventoryCappedFrom)
	}
	mentions(t, "compact capped graph", m.Degraded(), "inventory_capped_from", "120", "never fresh")

	// Partial stamp (missing content_fingerprint) degrades Provenance.
	partialDoc := map[string]any{
		"schema_version": SupportedSchema,
		"generated_head": "deadbeefcafe",
		"indexed_hash":   "0123456789abcdef0123456789abcdef01234567",
		"nodes":          oneNode(),
		"edges":          []any{},
		"meta": map[string]any{
			"map_engine": "devmap-rust",
			"devmap_rust": map[string]any{
				"generation_id":   9,
				"analysis_status": "ok",
			},
		},
	}
	pm, err := Load(writeGraph(t, partialDoc))
	if err != nil {
		t.Fatal(err)
	}
	mentions(t, "partial stamp graph", pm.Degraded(), "partial freshness stamp", "indexed_hash", "content_fingerprint")

	// Clean uncapped artifact stamp and repo_map stamp validate and pass IsFreshFor.
	stampPath := filepath.Join(dir, "clean.artifacts.json")
	cleanStampDoc := map[string]any{
		"version":        3,
		"writer":         "/usr/local/bin/devmap:100:1",
		"map_engine":     "devmap-rust",
		"generated_head": "deadbeef",
		"inputs": map[string]any{
			"generation_id":       9,
			"generated_head":      "deadbeef",
			"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
			"content_fingerprint": "c2:0123456789abcdef0123456789abcdef01234567",
		},
		"outputs": []map[string]any{
			{"role": "repo_map", "path": filepath.Join(dir, "repo_map.json"), "generation_id": 9},
		},
	}
	raw, _ := json.Marshal(cleanStampDoc)
	if err := os.WriteFile(stampPath, raw, 0o644); err != nil {
		t.Fatal(err)
	}
	cleanStamp, err := ReadArtifactStamp(stampPath)
	if err != nil {
		t.Fatal(err)
	}
	if !cleanStamp.IsFreshFor(9) || len(cleanStamp.Validate(9)) != 0 {
		t.Fatalf("clean artifact stamp should be fresh for gen 9, got issues: %v", cleanStamp.Validate(9))
	}

	repoMapPath := filepath.Join(dir, "clean_repo_map.json")
	cleanMapDoc := map[string]any{
		"map_engine":          "devmap-rust",
		"generated_head":      "deadbeef",
		"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
		"content_fingerprint": "c2:0123456789abcdef0123456789abcdef01234567",
		"freshness": map[string]any{
			"head_sha":      "deadbeef",
			"generation_id": 9,
			"pending_count": 0,
			"stamped": map[string]any{
				"generated_head":      "deadbeef",
				"indexed_hash":        "0123456789abcdef0123456789abcdef01234567",
				"content_fingerprint": "c2:0123456789abcdef0123456789abcdef01234567",
			},
		},
	}
	mapRaw, _ := json.Marshal(cleanMapDoc)
	if err := os.WriteFile(repoMapPath, mapRaw, 0o644); err != nil {
		t.Fatal(err)
	}
	rmStamp, err := ReadRepoMapStamp(repoMapPath)
	if err != nil {
		t.Fatal(err)
	}
	if !rmStamp.IsFreshFor(9) || len(rmStamp.Validate(9)) != 0 {
		t.Fatalf("clean repo_map stamp should be fresh for gen 9, got issues: %v", rmStamp.Validate(9))
	}
}
