package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestDispatchSearchHelp(t *testing.T) {
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"search", "--help"})
	restore()
	if code != 0 {
		t.Fatalf("exit %d, want 0 stderr=%s", code, stderr.String())
	}
	if strings.Contains(stderr.String(), "unknown command") {
		t.Fatalf("search was rejected as unknown: %s", stderr.String())
	}
}

func TestDispatchSearchWithoutQueryExits2(t *testing.T) {
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"search"})
	restore()
	if code != 2 {
		t.Fatalf("exit %d, want 2 stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "QUERY") {
		t.Fatalf("stderr=%q", stderr.String())
	}
}

func TestDispatchSearchInvalidTypeExits2(t *testing.T) {
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"search", "foo", "--type", "invalid_type"})
	restore()
	if code != 2 {
		t.Fatalf("exit %d, want 2 stderr=%s", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "unsupported search type") {
		t.Fatalf("stderr=%q", stderr.String())
	}
}

func TestSearchRoutingHeuristics(t *testing.T) {
	// Identifiers route to symbol
	if !identRegex.MatchString("ParseConfig") {
		t.Fatalf("ParseConfig should be recognized as identifier")
	}
	if !identRegex.MatchString("my_var_123") {
		t.Fatalf("my_var_123 should be recognized as identifier")
	}

	// Regex characters route to regex
	if !regexChars.MatchString("foo.*bar") {
		t.Fatalf("foo.*bar should be recognized as regex")
	}
	if !regexChars.MatchString("[0-9]+") {
		t.Fatalf("[0-9]+ should be recognized as regex")
	}
	if regexChars.MatchString("plainword") {
		t.Fatalf("plainword should not have regex chars")
	}
}

func TestUnifiedSearchResultStructure(t *testing.T) {
	res := UnifiedSearchResult{
		OK:          true,
		Query:       "testQuery",
		RoutingType: "symbol",
		EngineUsed:  "devmap",
		Total:       1,
		Shown:       1,
		Matches: []UnifiedMatch{
			{
				Path:       "src/lib.rs",
				SymbolName: "testQuery",
				Kind:       "Function",
				Score:      0.95,
				Line:       "10:1-10:20",
			},
		},
	}
	if !res.OK || res.Total != 1 || res.Matches[0].SymbolName != "testQuery" {
		t.Fatalf("unexpected UnifiedSearchResult payload: %+v", res)
	}
}

func TestRouteDevmapPreservesCompletenessMetadataInJSON(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("fake devmap script uses #!/bin/sh")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	script := "#!/bin/sh\n" +
		"case \" $* \" in *\" --help \"*) echo '--graph-output <PATH>'; exit 0;; esac\n" +
		"for a in \"$@\"; do case \"$a\" in\n" +
		"  status)\n" +
		"    echo '{\"generation_id\":4,\"node_count\":10,\"edge_count\":20,\"pending_count\":0,\"quarantined_count\":0,\"is_fresh\":false,\"degraded_reason\":null,\"coverage_gaps\":{\"call_blind\":{\"count\":1}}}'\n" +
		"    exit 0;;\n" +
		"  search)\n" +
		"    echo '{\"items\":[{\"file_path\":\"src/lib.rs\",\"kind\":\"Function\",\"score\":0.9,\"source_span\":\"1:1-2:1\",\"symbol_name\":\"Foo\"}],\"hidden\":0,\"note\":\"keyword fallback used\",\"walk_incomplete\":\"partial corpus\"}'\n" +
		"    exit 0;;\n" +
		"esac; done\n" +
		"echo '{}'\n"
	if err := os.WriteFile(bin, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DEVMAP_BIN", bin)

	for _, tc := range []struct {
		name string
		fn   func(context.Context, string, string, int) (UnifiedSearchResult, error)
	}{
		{"symbol", routeDevmapSymbol},
		{"ast", routeDevmapAst},
	} {
		t.Run(tc.name, func(t *testing.T) {
			res, err := tc.fn(context.Background(), dir, "Foo", 10)
			if err != nil {
				t.Fatalf("route %s failed: %v", tc.name, err)
			}
			if !res.Stale {
				t.Errorf("Stale = false, want true")
			}
			if res.Note != "keyword fallback used" {
				t.Errorf("Note = %q, want %q", res.Note, "keyword fallback used")
			}
			joined := strings.Join(res.Degraded, "\n")
			if !strings.Contains(joined, "partial corpus") || !strings.Contains(joined, "coverage gaps (call_blind)") {
				t.Errorf("Degraded = %v, want walk_incomplete and coverage_gaps entries", res.Degraded)
			}
			raw, err := json.Marshal(res)
			if err != nil {
				t.Fatalf("json.Marshal: %v", err)
			}
			var decoded map[string]any
			if err := json.Unmarshal(raw, &decoded); err != nil {
				t.Fatalf("json.Unmarshal: %v", err)
			}
			if decoded["stale"] != true || decoded["note"] != "keyword fallback used" {
				t.Errorf("JSON missing stale/note: %s", raw)
			}
			if _, ok := decoded["degraded"]; !ok {
				t.Errorf("JSON missing degraded: %s", raw)
			}
		})
	}
}
