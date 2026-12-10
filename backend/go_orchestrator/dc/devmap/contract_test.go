package devmap

import (
	"encoding/json"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"testing"
)

func TestContentBearingKeysMatchRustContract(t *testing.T) {
	rustModel := filepath.Join("..", "..", "..", "..", "rust", "devmap-query", "src", "model.rs")
	raw, err := os.ReadFile(rustModel)
	if err != nil {
		t.Fatalf("read rust model.rs: %v", err)
	}
	re := regexp.MustCompile(`(?s)pub const CONTENT_BEARING_KEYS:\s*&\[&str\]\s*=\s*&\[(.*?)\];`)
	m := re.FindSubmatch(raw)
	if len(m) < 2 {
		t.Fatalf("CONTENT_BEARING_KEYS not found in %s", rustModel)
	}
	strRe := regexp.MustCompile(`"([^"]+)"`)
	matches := strRe.FindAllSubmatch(m[1], -1)
	var rustKeys []string
	for _, sm := range matches {
		rustKeys = append(rustKeys, string(sm[1]))
	}
	goKeys := append([]string(nil), ContentBearingKeys...)
	sort.Strings(rustKeys)
	sort.Strings(goKeys)
	if strings.Join(rustKeys, ",") != strings.Join(goKeys, ",") {
		t.Fatalf("ContentBearingKeys drift between Go and Rust:\n  Go:   %v\n  Rust: %v", goKeys, rustKeys)
	}
	for _, k := range ContentBearingKeys {
		if !IsContentBearingKey("unit", k, "some code") {
			t.Fatalf("IsContentBearingKey(\"unit\", %q, \"some code\") = false, want true", k)
		}
	}
	if IsContentBearingKey("evidence", "source", "Resolver") {
		t.Fatal("evidence.source=Resolver must be treated as provenance, not file content")
	}
	if !IsContentBearingKey("evidence", "source", "raw file content") {
		t.Fatal("evidence.source with non-ResolutionSource value must be treated as content-bearing")
	}
}

func TestAll14QueryKindsMapToWarmMCPTools(t *testing.T) {
	c := New("/bin/false", "/tmp/repo")
	cases := []struct {
		query    AdvancedQuery
		wantTool string
	}{
		{AdvancedQuery{Kind: QueryExplore, Query: "Router", Depth: 2, Budget: 1000}, "devmap_explore"},
		{AdvancedQuery{Kind: QueryImpact, Query: "Router", Depth: 2, Budget: 1000}, "devmap_impact"},
		{AdvancedQuery{Kind: QueryTrace, Query: "A", To: "B", Depth: 2, Budget: 1000}, "devmap_trace"},
		{AdvancedQuery{Kind: QueryAffected, Targets: []string{"a.go"}, Depth: 2, Budget: 1000}, "devmap_affected_tests"},
		{AdvancedQuery{Kind: QueryAskEvidence, Query: "how does auth work", Budget: 1000}, "devmap_ask_evidence"},
		{AdvancedQuery{Kind: QueryBlast, Since: "HEAD~1", Depth: 2, Budget: 1000}, "devmap_blast"},
		{AdvancedQuery{Kind: QuerySuspects, Query: "auth timeout", Since: "HEAD~5", Budget: 1000}, "devmap_suspects"},
		{AdvancedQuery{Kind: QuerySkeleton, File: "a.go", Budget: 1000}, "devmap_skeleton"},
		{AdvancedQuery{Kind: QueryLiterals, Query: "API_KEY", Budget: 1000}, "devmap_literals"},
		{AdvancedQuery{Kind: QueryDocDrift, Budget: 1000}, "devmap_doc_drift"},
		{AdvancedQuery{Kind: QueryRoutes, Budget: 1000}, "devmap_routes"},
		{AdvancedQuery{Kind: QueryAPIImpact, Route: "POST /login", Budget: 1000}, "devmap_api_impact"},
		{AdvancedQuery{Kind: QueryCypher, Query: "MATCH (n) RETURN n LIMIT 1"}, "devmap_cypher"},
		{AdvancedQuery{Kind: QueryPreview, File: "a.go", Content: "package a"}, "devmap_preview"},
	}
	for _, tc := range cases {
		t.Run(string(tc.query.Kind), func(t *testing.T) {
			if err := ValidateAdvancedQuery(tc.query); err != nil {
				t.Fatalf("ValidateAdvancedQuery(%s): %v", tc.query.Kind, err)
			}
			budget := tc.query.Budget
			if budget == 0 {
				budget = 3000
			}
			tool, args, ok := c.mapAdvancedWarmTool(tc.query, budget)
			if !ok {
				t.Fatalf("mapAdvancedWarmTool(%s) returned ok=false", tc.query.Kind)
			}
			if tool != tc.wantTool {
				t.Fatalf("tool = %q, want %q", tool, tc.wantTool)
			}
			if args == nil {
				t.Fatalf("args for %s is nil", tc.query.Kind)
			}
		})
	}
}

func TestExtractAtomicSnapshotRejectsLegacyOrMissingSnapshot(t *testing.T) {
	if _, err := extractAtomicSnapshot(json.RawMessage(`{"definitions":{}}`), QueryExplore); err == nil || !strings.Contains(err.Error(), "upgrade the devmap binary") {
		t.Fatalf("missing snapshot error = %v, want upgrade message", err)
	}
	legacy := json.RawMessage(`{"snapshot":{"host_contract_version":1,"db_path":"db","generation_id":1,"reader_ready":true,"query_ready":true}}`)
	if _, err := extractAtomicSnapshot(legacy, QueryExplore); err == nil || !strings.Contains(err.Error(), "upgrade the devmap binary") {
		t.Fatalf("legacy v1 status error = %v, want upgrade message", err)
	}
}
