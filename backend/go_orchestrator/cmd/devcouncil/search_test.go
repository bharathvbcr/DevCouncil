package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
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

// installFakeDevmapForSearch writes a shell stub that logs every invocation's
// argv (one command per line, tab-separated) and emits canned JSON for search,
// ast, and status subcommands.
func installFakeDevmapForSearch(t *testing.T, scriptBody string) (root, argvLog string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("fake devmap is a shell script")
	}
	dir := t.TempDir()
	root = filepath.Join(dir, "repo")
	if err := os.MkdirAll(root, 0o755); err != nil {
		t.Fatal(err)
	}
	argvLog = filepath.Join(dir, "argv.log")
	bin := filepath.Join(dir, "devmap")
	script := "#!/bin/sh\n" +
		"first=1\n" +
		"for a in \"$@\"; do\n" +
		"  if [ $first -eq 1 ]; then printf '%s' \"$a\" >> \"$DEVMAP_ARGV_LOG\"; first=0\n" +
		"  else printf '\\t%s' \"$a\" >> \"$DEVMAP_ARGV_LOG\"; fi\n" +
		"done\n" +
		"printf '\\n' >> \"$DEVMAP_ARGV_LOG\"\n" +
		scriptBody + "\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DEVMAP_ARGV_LOG", argvLog)
	t.Setenv("DEVMAP_BIN", bin)
	t.Setenv("HOME", t.TempDir())
	return root, argvLog
}

func readArgvLines(t *testing.T, path string) [][]string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	raw := strings.TrimSuffix(string(data), "\n")
	if raw == "" {
		return nil
	}
	lines := strings.Split(raw, "\n")
	out := make([][]string, 0, len(lines))
	for _, line := range lines {
		out = append(out, strings.Split(line, "\t"))
	}
	return out
}

func TestSearchAstAndStructuralRouteToDevmapAst(t *testing.T) {
	for _, searchType := range []string{"ast", "structural"} {
		t.Run(searchType, func(t *testing.T) {
			root, argvLog := installFakeDevmapForSearch(t, `
if [ "$2" = "ast" ]; then
  printf '%s\n' '{"matches":[{"path":"backend/go_orchestrator/config.go","language":"go","kind":"Function","name":"ParseConfig","qualified_name":"ParseConfig","span_start":120,"span_end":450,"exported":true,"engine":"TreeSitter","parse_outcome":"Parsed"}],"shown":1,"total":3,"hidden":2,"truncated":true,"corpus_symbols":42,"unmatched_filters":[]}'
  exit 0
fi
printf 'unexpected subcommand: %s\n' "$2" >&2
exit 2
`)
			stdout, restoreOut := swapStdout(t)
			stderr, restoreErr := swapStderr(t)
			code := dispatch([]string{
				"search", "ParseConfig",
				"--type", searchType,
				"--path", "backend/go_orchestrator",
				"--max", "10",
				"--project-root", root,
				"--json",
			})
			restoreErr()
			restoreOut()

			if code != 0 {
				t.Fatalf("exit %d, want 0; stderr=%s stdout=%s", code, stderr.String(), stdout.String())
			}

			invocations := readArgvLines(t, argvLog)
			if len(invocations) != 1 {
				t.Fatalf("expected 1 devmap invocation, got %d: %v", len(invocations), invocations)
			}
			wantArgs := []string{
				"--json", "ast", "--limit", "10", "--path", "backend/go_orchestrator", "--", "ParseConfig",
			}
			if !reflect.DeepEqual(invocations[0], wantArgs) {
				t.Fatalf("devmap argv = %v, want %v", invocations[0], wantArgs)
			}

			var res UnifiedSearchResult
			if err := json.Unmarshal(stdout.Bytes(), &res); err != nil {
				t.Fatalf("invalid json stdout %q: %v", stdout.String(), err)
			}
			if !res.OK || res.RoutingType != "structural" || res.EngineUsed != "devmap" {
				t.Fatalf("unexpected envelope: %+v", res)
			}
			if res.Total != 3 || res.Shown != 1 || !res.Truncated {
				t.Fatalf("unexpected counts: total=%d shown=%d truncated=%v", res.Total, res.Shown, res.Truncated)
			}
			if len(res.Matches) != 1 {
				t.Fatalf("expected 1 match, got %d", len(res.Matches))
			}
			m := res.Matches[0]
			if m.Path != "backend/go_orchestrator/config.go" || m.SymbolName != "ParseConfig" || m.Kind != "Function" || m.SpanStart != 120 || m.SpanEnd != 450 {
				t.Fatalf("unexpected match: %+v", m)
			}
		})
	}
}

func TestSearchSymbolForwardsPathKeepsDefaultBudgetAndCapsMatches(t *testing.T) {
	root, argvLog := installFakeDevmapForSearch(t, `
if [ "$2" = "search" ]; then
  printf '%s\n' '{"items":[{"file_path":"src/auth/a.go","kind":"Function","score":1.0,"source_span":"fn A","symbol_name":"SessionStoreA"},{"file_path":"src/auth/b.go","kind":"Function","score":0.9,"source_span":"fn B","symbol_name":"SessionStoreB"},{"file_path":"src/auth/c.go","kind":"Function","score":0.8,"source_span":"fn C","symbol_name":"SessionStoreC"}],"hidden":4}'
  exit 0
fi
if [ "$2" = "status" ]; then
  printf '%s\n' '{"generation_id":1,"node_count":10,"is_fresh":true}'
  exit 0
fi
exit 2
`)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"search", "SessionStore",
		"--type", "symbol",
		"--path", "src/auth",
		"--max", "2",
		"--project-root", root,
		"--json",
	})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("exit %d, want 0; stderr=%s stdout=%s", code, stderr.String(), stdout.String())
	}

	invocations := readArgvLines(t, argvLog)
	if len(invocations) < 1 {
		t.Fatalf("expected devmap search invocation, got none")
	}
	wantArgs := []string{
		"--json", "search", "--budget", "2000", "--path", "src/auth", "--", "SessionStore",
	}
	if !reflect.DeepEqual(invocations[0], wantArgs) {
		t.Fatalf("devmap search argv = %v, want %v", invocations[0], wantArgs)
	}

	var res UnifiedSearchResult
	if err := json.Unmarshal(stdout.Bytes(), &res); err != nil {
		t.Fatalf("invalid json stdout %q: %v", stdout.String(), err)
	}
	if !res.OK || res.RoutingType != "symbol" || res.EngineUsed != "devmap" {
		t.Fatalf("unexpected envelope: %+v", res)
	}
	// Total = 3 returned + 4 hidden = 7; capped to --max 2.
	if res.Total != 7 || res.Shown != 2 || !res.Truncated || len(res.Matches) != 2 {
		t.Fatalf("unexpected counts: total=%d shown=%d truncated=%v matches=%d", res.Total, res.Shown, res.Truncated, len(res.Matches))
	}
}

func TestSearchSymbolDefaultMaxKeeps2000TokenBudget(t *testing.T) {
	root, argvLog := installFakeDevmapForSearch(t, `
if [ "$2" = "search" ]; then
  printf '%s\n' '{"items":[{"file_path":"src/auth/a.go","kind":"Struct","score":1.0,"source_span":"type SessionStore","symbol_name":"SessionStore"}],"hidden":0}'
  exit 0
fi
if [ "$2" = "status" ]; then
  printf '%s\n' '{"generation_id":1,"node_count":10,"is_fresh":true}'
  exit 0
fi
exit 2
`)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"search", "SessionStore",
		"--type", "symbol",
		"--project-root", root,
		"--json",
	})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("exit %d, want 0; stderr=%s stdout=%s", code, stderr.String(), stdout.String())
	}

	invocations := readArgvLines(t, argvLog)
	wantArgs := []string{"--json", "search", "--budget", "2000", "--", "SessionStore"}
	if len(invocations) < 1 || !reflect.DeepEqual(invocations[0], wantArgs) {
		t.Fatalf("devmap search argv = %v, want %v", invocations, wantArgs)
	}
}

func TestSearchAstFailsClosedWhenDevmapRejectsPathFlag(t *testing.T) {
	root, _ := installFakeDevmapForSearch(t, `
printf "error: unexpected argument '--path' found\n" >&2
exit 2
`)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"search", "ParseConfig",
		"--type", "ast",
		"--path", "backend/go_orchestrator",
		"--project-root", root,
		"--json",
	})
	restoreErr()
	restoreOut()

	if code == 0 {
		t.Fatalf("expected non-zero exit on unsupported --path, got 0; stdout=%s", stdout.String())
	}
	if strings.Contains(stdout.String(), `"ok": true`) {
		t.Fatalf("must not emit ok:true on failure, stdout=%s", stdout.String())
	}
	if !strings.Contains(stderr.String(), "--path") {
		t.Fatalf("expected remediation error mentioning --path, stderr=%q", stderr.String())
	}
}

func TestSearchSymbolExplicitFailsClosedOnDevmapError(t *testing.T) {
	root, _ := installFakeDevmapForSearch(t, `
printf "index not built\n" >&2
exit 1
`)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"search", "SessionStore",
		"--type", "symbol",
		"--project-root", root,
		"--json",
	})
	restoreErr()
	restoreOut()

	if code == 0 {
		t.Fatalf("expected non-zero exit for explicit --type symbol error, got 0; stdout=%s", stdout.String())
	}
	if !strings.Contains(stderr.String(), "devmap symbol search") {
		t.Fatalf("unexpected stderr=%q", stderr.String())
	}
}

func TestSearchAstFencesHyphenQueryBehindDoubleDash(t *testing.T) {
	root, argvLog := installFakeDevmapForSearch(t, `
if [ "$2" = "ast" ]; then
  printf '%s\n' '{"matches":[],"shown":0,"total":0,"hidden":0,"truncated":false,"corpus_symbols":5,"unmatched_filters":[]}'
  exit 0
fi
exit 2
`)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"search", "--type", "ast", "--max", "5", "--project-root", root, "--json", "--", "-flaglike",
	})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("exit %d, want 0; stderr=%s stdout=%s", code, stderr.String(), stdout.String())
	}
	invocations := readArgvLines(t, argvLog)
	wantArgs := []string{"--json", "ast", "--limit", "5", "--", "-flaglike"}
	if len(invocations) != 1 || !reflect.DeepEqual(invocations[0], wantArgs) {
		t.Fatalf("devmap argv = %v, want %v", invocations, wantArgs)
	}
}

const qualifiedSearchDevmap = `
if [ "$2" = "search" ]; then
  printf '%s\n' "{\"items\":$SEARCH_ITEMS,\"hidden\":0,\"note\":\"file shadows a symbol\",\"walk_incomplete\":\"partial corpus\"}"
  exit 0
fi
if [ "$2" = "status" ]; then
  printf '%s\n' '{"generation_id":1,"node_count":10,"is_fresh":false}'
  exit 0
fi
exit 2
`

const oneSearchItem = `[{"file_path":"a.go","kind":"Function","score":1.0,"source_span":"fn Foo","symbol_name":"Foo"}]`

func TestSearchSymbolCarriesCompletenessMetadataInJSON(t *testing.T) {
	root, _ := installFakeDevmapForSearch(t, qualifiedSearchDevmap)
	t.Setenv("SEARCH_ITEMS", oneSearchItem)
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{"search", "Foo", "--type", "symbol", "--project-root", root, "--json"})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("exit %d, want 0; stderr=%s stdout=%s", code, stderr.String(), stdout.String())
	}
	var res UnifiedSearchResult
	if err := json.Unmarshal(stdout.Bytes(), &res); err != nil {
		t.Fatalf("invalid json stdout %q: %v", stdout.String(), err)
	}
	if !res.Stale || res.Note != "file shadows a symbol" || !strings.Contains(strings.Join(res.Degraded, "\n"), "partial corpus") {
		t.Fatalf("completeness metadata dropped: %s", stdout.String())
	}
}

func TestSearchSymbolTextModeReportsQualificationsOnStderr(t *testing.T) {
	for name, items := range map[string]string{"matches": oneSearchItem, "no matches": `[]`} {
		t.Run(name, func(t *testing.T) {
			root, _ := installFakeDevmapForSearch(t, qualifiedSearchDevmap)
			t.Setenv("SEARCH_ITEMS", items)
			stdout, restoreOut := swapStdout(t)
			stderr, restoreErr := swapStderr(t)
			code := dispatch([]string{"search", "Foo", "--type", "symbol", "--project-root", root})
			restoreErr()
			restoreOut()

			if code != 0 {
				t.Fatalf("exit %d, want 0; stderr=%s", code, stderr.String())
			}
			for _, want := range []string{
				"note: file shadows a symbol\n",
				"degraded: devmap says the answer is partial: partial corpus\n",
				"degraded: the index is older than the working tree",
			} {
				if !strings.Contains(stderr.String(), want) {
					t.Errorf("stderr lacks %q: %s", want, stderr.String())
				}
			}
			if strings.Contains(stdout.String(), "degraded:") || strings.Contains(stdout.String(), "note:") {
				t.Errorf("qualifications leaked to stdout: %s", stdout.String())
			}
		})
	}
}
