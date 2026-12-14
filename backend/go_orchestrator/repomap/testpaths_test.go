package repomap

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestIsTestPathMatchesSharedProtocolFixture(t *testing.T) {
	fixturePath := filepath.Join("..", "..", "..", "protocols", "test-paths", "v1.json")
	raw, err := os.ReadFile(fixturePath)
	if err != nil {
		t.Fatalf("read protocol fixture %s: %v", fixturePath, err)
	}
	var fixture struct {
		Rows []struct {
			Path string `json:"path"`
			Test bool   `json:"test"`
		} `json:"rows"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("parse protocol fixture: %v", err)
	}
	if len(fixture.Rows) == 0 {
		t.Fatal("protocol fixture has no rows")
	}
	for _, tc := range fixture.Rows {
		if got := isTestPath(tc.Path); got != tc.Test {
			t.Errorf("isTestPath(%q) = %v, want %v", tc.Path, got, tc.Test)
		}
	}
}

func TestLoadExcludesTestRoleNodesFromAdjacencyUsingPersistedRole(t *testing.T) {
	// `qa/harness.rs` has a non-test path but persisted role "test" -> must be excluded.
	// `billing/foo_tests.rs` has a test-looking path but persisted role "production" -> must be included.
	raw := []byte(`{
		"schema_version": 2,
		"meta": {
			"devmap_rust": {
				"node_roles_persisted": true
			}
		},
		"nodes": [
			{"id": "auth/service.rs::verify", "kind": "function", "path": "auth/service.rs", "area": "auth", "role": "production"},
			{"id": "billing/foo_tests.rs::charge", "kind": "function", "path": "billing/foo_tests.rs", "area": "billing", "role": "production"},
			{"id": "qa/harness.rs::check", "kind": "function", "path": "qa/harness.rs", "area": "qa", "role": "test"}
		],
		"edges": [
			{"source": "billing/foo_tests.rs::charge", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"},
			{"source": "qa/harness.rs::check", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"}
		]
	}`)

	p := filepath.Join(t.TempDir(), "code_graph.json")
	if err := os.WriteFile(p, raw, 0o644); err != nil {
		t.Fatalf("write graph: %v", err)
	}

	m, err := Load(p)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if m.Provenance().NodeRolesPersisted == nil || !*m.Provenance().NodeRolesPersisted {
		t.Fatal("expected Provenance().NodeRolesPersisted == true")
	}
	// AreaForPath still resolves test files even though their edges are excluded from adjacency.
	if area, ok := m.AreaForPath("qa/harness.rs"); !ok || area != "qa" {
		t.Fatalf("AreaForPath(qa/harness.rs) = (%q, %v), want (\"qa\", true)", area, ok)
	}

	got := m.Neighbours("auth")
	if len(got) != 1 || got[0] != "billing" {
		t.Fatalf("Neighbours(auth) = %v, want [billing]", got)
	}
	if got := m.Neighbours("qa"); len(got) != 0 {
		t.Fatalf("Neighbours(qa) = %v, want []", got)
	}
}

func TestLoadCompactPreservesPersistedNodeRole(t *testing.T) {
	raw := []byte(`{
		"encoding": "devmap-compact-v1",
		"schema_version": 2,
		"interned_tables": ["nodes", "edges"],
		"meta": {
			"devmap_rust": {
				"node_roles_persisted": true
			}
		},
		"nodes": {
			"fields": [["id","s"],["kind","s"],["path","s"],["area","s"],["community","s"],["role","s"]],
			"rows": [
				[0, 1, 2, 3, 4, 5],
				[6, 1, 7, 8, 4, 9],
				[12, 1, 13, 14, 4, 5]
			]
		},
		"edges": {
			"fields": [["source","s"],["target","s"],["kind","s"],["confidence","s"]],
			"rows": [
				[6, 0, 10, 11],
				[12, 0, 10, 11]
			]
		},
		"strings": [
			"auth/service.rs::verify",
			"function",
			"auth/service.rs",
			"auth",
			"",
			"production",
			"qa/harness.rs::check",
			"qa/harness.rs",
			"qa",
			"test",
			"calls",
			"extracted",
			"billing/invoice.rs::charge",
			"billing/invoice.rs",
			"billing"
		]
	}`)

	p := filepath.Join(t.TempDir(), "code_graph.json")
	if err := os.WriteFile(p, raw, 0o644); err != nil {
		t.Fatalf("write compact graph: %v", err)
	}

	m, err := Load(p)
	if err != nil {
		t.Fatalf("Load compact: %v", err)
	}
	got := m.Neighbours("auth")
	if len(got) != 1 || got[0] != "billing" {
		t.Fatalf("Neighbours(auth) from compact graph = %v, want [billing] (test-role edge must be excluded)", got)
	}
}

func TestLoadLegacyGraphWithoutRoleFallsBackToTestPathProtocol(t *testing.T) {
	raw := []byte(`{
		"schema_version": 2,
		"nodes": [
			{"id": "auth/service.rs::verify", "kind": "function", "path": "auth/service.rs", "area": "auth"},
			{"id": "billing/invoice.rs::charge", "kind": "function", "path": "billing/invoice.rs", "area": "billing"},
			{"id": "qa/auth_tests.rs::t1", "kind": "function", "path": "qa/auth_tests.rs", "area": "qa"},
			{"id": "web/auth.tests.ts::t2", "kind": "function", "path": "web/auth.tests.ts", "area": "web"},
			{"id": "ui/auth-tests.js::t3", "kind": "function", "path": "ui/auth-tests.js", "area": "ui"}
		],
		"edges": [
			{"source": "billing/invoice.rs::charge", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"},
			{"source": "qa/auth_tests.rs::t1", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"},
			{"source": "web/auth.tests.ts::t2", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"},
			{"source": "ui/auth-tests.js::t3", "target": "auth/service.rs::verify", "kind": "calls", "confidence": "extracted"}
		]
	}`)

	p := filepath.Join(t.TempDir(), "code_graph.json")
	if err := os.WriteFile(p, raw, 0o644); err != nil {
		t.Fatalf("write legacy graph: %v", err)
	}

	m, err := Load(p)
	if err != nil {
		t.Fatalf("Load legacy: %v", err)
	}
	if m.Provenance().NodeRolesPersisted != nil {
		t.Fatalf("expected legacy graph Provenance().NodeRolesPersisted == nil, got %v", *m.Provenance().NodeRolesPersisted)
	}
	got := m.Neighbours("auth")
	if len(got) != 1 || got[0] != "billing" {
		t.Fatalf("Neighbours(auth) for legacy graph = %v, want [billing]", got)
	}
}
