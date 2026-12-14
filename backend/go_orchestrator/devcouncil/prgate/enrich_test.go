package prgate

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

func TestEnrichWarmMCPHelperProcess(t *testing.T) {
	if os.Getenv("GO_WANT_PRGATE_ENRICH_MCP") != "1" {
		return
	}
	repoRoot := os.Getenv("ENRICH_HELPER_ROOT")
	spawnFile := os.Getenv("ENRICH_HELPER_SPAWN_FILE")
	mode := os.Getenv("ENRICH_HELPER_MODE")

	// Identify the invoked devmap subcommand (after "--") so CLI `status`
	// requests (routed to CLI rather than warm MCP) are answered cleanly and
	// tracked separately from warm `mcp` spawns.
	subcmd := ""
	for i, arg := range os.Args {
		if arg == "--" {
			rest := os.Args[i+1:]
			for j := 0; j < len(rest); j++ {
				if rest[j] == "--root" && j+1 < len(rest) {
					j++
					continue
				}
				if strings.HasPrefix(rest[j], "-") {
					continue
				}
				subcmd = rest[j]
				break
			}
			break
		}
	}

	if spawnFile != "" {
		f, err := os.OpenFile(spawnFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
		if err == nil {
			_, _ = fmt.Fprintf(f, "%s:%d\n", subcmd, os.Getpid())
			_ = f.Close()
		}
	}

	if subcmd == "status" {
		statusPayload, _ := json.Marshal(map[string]any{
			"db_path":       filepath.Join(repoRoot, "db.sqlite"),
			"is_fresh":      true,
			"generation_id": 1,
			"node_count":    10,
			"edge_count":    5,
			"reader_ready":  true,
			"query_ready":   true,
		})
		_, _ = fmt.Fprintf(os.Stdout, "%s\n", statusPayload)
		os.Exit(0)
	}

	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 64<<10), 4<<20)
	for scanner.Scan() {
		var req struct {
			ID     json.RawMessage `json:"id"`
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
		}
		if err := json.Unmarshal(scanner.Bytes(), &req); err != nil {
			continue
		}
		if len(req.ID) == 0 {
			continue
		}
		var result any
		switch req.Method {
		case "initialize":
			result = map[string]any{"protocolVersion": "2025-11-25", "capabilities": map[string]any{}}
		case "tools/call":
			var p struct {
				Name      string         `json:"name"`
				Arguments map[string]any `json:"arguments"`
			}
			_ = json.Unmarshal(req.Params, &p)
			if mode == "fail-all" {
				result = map[string]any{
					"isError": true,
					"content": []map[string]any{{"type": "text", "text": "simulated enrichment failure"}},
				}
				break
			}
			if mode == "slow" {
				time.Sleep(500 * time.Millisecond)
			}
			repoAttr := map[string]any{"root": repoRoot, "store": filepath.Join(repoRoot, "db.sqlite")}
			switch p.Name {
			case "devmap_status":
				result = map[string]any{"structuredContent": map[string]any{
					"repository": repoAttr,
					"db_path":    filepath.Join(repoRoot, "db.sqlite"),
					"is_fresh":   true, "generation_id": 1, "node_count": 10, "edge_count": 5,
					"reader_ready": true, "query_ready": true,
				}}
			case "devmap_neighbors":
				targets, _ := p.Arguments["targets"].([]any)
				entries := make([]map[string]any, 0, len(targets))
				for _, rawT := range targets {
					ts, _ := rawT.(string)
					entries = append(entries, map[string]any{
						"target": ts,
						"callers": map[string]any{
							"items": []map[string]any{
								{"source_file": "cmd/main.go", "source_symbol": "cmd/main.go::main", "target_file": "pkg/a.go", "target_symbol": ts, "edge_kind": "calls", "confidence": 0.95},
							},
							"hidden": 0,
						},
						"callees": map[string]any{
							"items": []map[string]any{
								{"source_file": "pkg/a.go", "source_symbol": ts, "target_file": "util/helper.go", "target_symbol": "util/helper.go::Help", "edge_kind": "calls", "confidence": 0.9},
							},
							"hidden": 0,
						},
					})
				}
				result = map[string]any{"structuredContent": map[string]any{
					"repository": repoAttr,
					"neighbors":  entries,
				}}
			case "devmap_dependencies":
				target, _ := p.Arguments["target"].(string)
				items := []map[string]any{
					// Cross-module edge: pkg -> util
					{"source_file": target, "source_symbol": target + "::Run", "target_file": "util/helper.go", "target_symbol": "util/helper.go::Help", "edge_kind": "calls", "confidence": 0.9},
					// Same-module edge (should be excluded from CrossModuleDeps)
					{"source_file": target, "source_symbol": target + "::Run", "target_file": "pkg/same.go", "target_symbol": "pkg/same.go::Local", "edge_kind": "calls", "confidence": 0.9},
				}
				result = map[string]any{"structuredContent": map[string]any{
					"repository": repoAttr,
					"items":      items,
					"hidden":     0,
				}}
			case "devmap_dead_symbols":
				items := []map[string]any{
					// Inside changed file: MUST be kept.
					{"file_path": "pkg/a.go", "symbol_name": "DEAD_CHANGED_SYM", "confidence": 0.92, "is_exempt": false},
					// Outside changed files (unrelated repo debt): MUST be filtered out.
					{"file_path": "legacy/unrelated.go", "symbol_name": "UNRELATED_DEBT_SYM", "confidence": 0.99, "is_exempt": false},
				}
				result = map[string]any{"structuredContent": map[string]any{
					"repository": repoAttr,
					"items":      items,
					"hidden":     0,
				}}
			case "devmap_preview":
				file, _ := p.Arguments["file"].(string)
				if file == "pkg/unparseable.go" {
					result = map[string]any{"structuredContent": map[string]any{
						"repository":       repoAttr,
						"file_path":        file,
						"parse_status":     "Failed",
						"delta_available":  false,
						"file_is_indexed":  true,
						"compared_against": "nothing",
						"degraded_reason":  "parse failed",
						"symbols":          []any{},
						"broken_callers":   map[string]any{"items": []any{}, "shown": 0, "hidden": 0, "total": 0, "truncated": false},
					}}
				} else {
					result = map[string]any{"structuredContent": map[string]any{
						"repository":       repoAttr,
						"file_path":        file,
						"parse_status":     "Clean",
						"delta_available":  true,
						"file_is_indexed":  true,
						"compared_against": "disk",
						"symbols": []map[string]any{
							{"symbol_name": "Run", "qualified_name": file + "::Run", "kind": "function", "change": "SignatureChanged"},
						},
						"broken_callers": map[string]any{
							"items": []map[string]any{
								{"target_symbol": file + "::BROKEN_TARGET_SYM", "caller_file": "cmd/main.go", "caller_symbol": "cmd/main.go::BROKEN_CALLER_SYM", "confidence": 0.95},
							},
							"shown": 1, "hidden": 0, "total": 1, "truncated": false,
						},
					}}
				}
			}
		}
		resp, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
		_, _ = fmt.Fprintf(os.Stdout, "%s\n", resp)
	}
	os.Exit(0)
}

func makeWarmEnrichClient(t *testing.T, root, spawnFile, mode string) *devmap.Client {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell wrapper requires unix")
	}
	wrapper := filepath.Join(t.TempDir(), "devmap")
	script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_PRGATE_ENRICH_MCP=1\nexport ENRICH_HELPER_ROOT=%q\nexport ENRICH_HELPER_SPAWN_FILE=%q\nexport ENRICH_HELPER_MODE=%q\nexec %q -test.run=^TestEnrichWarmMCPHelperProcess$ -- \"$@\"\n", root, spawnFile, mode, os.Args[0])
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return devmap.NewWarm(wrapper, root)
}

func enrichedBlastFixture() *devmap.Blast {
	seeds := make([]devmap.BlastSeed, 0, 20)
	for i := 0; i < 20; i++ {
		seeds = append(seeds, devmap.BlastSeed{
			FilePath:      "pkg/a.go",
			QualifiedName: fmt.Sprintf("pkg/a.go::SECRET_SYM_%02d", i),
			StartLine:     i*10 + 1,
			EndLine:       i*10 + 8,
			ChangedLines:  i + 1,
			DeletionOnly:  i == 0,
		})
	}
	return &devmap.Blast{
		Change:   testBase + ".." + testHead,
		Complete: true,
		ChangedFiles: []devmap.BlastChangedFile{
			{Path: "pkg/a.go", Status: "modified"},
			{Path: "pkg/unparseable.go", Status: "modified"},
		},
		Seeds:    seeds,
		Impacted: []devmap.BlastImpact{{Distance: 1, FilePath: "cmd/main.go", QualifiedName: "cmd/main.go::main"}},
		Files: []devmap.BlastImpactedFile{
			{Path: "pkg/a.go", Symbols: 20, NearestDistance: 0, Changed: true},
			{Path: "cmd/main.go", Symbols: 1, NearestDistance: 1, Changed: false},
		},
		Modules: []devmap.BlastImpactedModule{
			{Path: "pkg", Files: 1, Symbols: 20, NearestDistance: 0, Changed: true, TestSignal: "stale"},
			{Path: "cmd", Files: 1, Symbols: 1, NearestDistance: 1, Changed: false, TestSignal: "none"},
		},
		Tests:        []devmap.BlastTest{{Distance: 1, Path: "pkg/a_test.go"}},
		Owners:       []devmap.BlastOwner{{Name: "Alice", Email: "alice.private@example.com"}},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}
}

func TestEnrichGraphWarmSessionPathsModeAndPrivacy(t *testing.T) {
	root := t.TempDir()
	spawnFile := filepath.Join(t.TempDir(), "spawns.txt")
	dm := makeWarmEnrichClient(t, root, spawnFile, "")
	defer func() { _ = dm.Close() }()

	b := enrichedBlastFixture()
	enrich := EnrichGraph(context.Background(), EnrichInput{
		Client:  dm,
		Blast:   b,
		Detail:  BlastDetailPaths,
		Budget:  2000,
		Timeout: 10 * time.Second,
		ReadBaseFile: func(_ context.Context, repoPath string) (string, error) {
			return "package pkg\nfunc Run() {}\n", nil
		},
	})

	// Verify ONE warm `mcp` process was spawned for Neighbors + Deps + Dead +
	// Preview, and at most ONE memoized CLI `status` process via devmap.WithCall.
	rawSpawns, err := os.ReadFile(spawnFile)
	if err != nil {
		t.Fatalf("read spawn file: %v", err)
	}
	spawns := strings.Split(strings.TrimSpace(string(rawSpawns)), "\n")
	mcpSpawns := 0
	statusSpawns := 0
	for _, s := range spawns {
		switch {
		case strings.HasPrefix(s, "mcp:"):
			mcpSpawns++
		case strings.HasPrefix(s, "status:"):
			statusSpawns++
		default:
			t.Fatalf("unexpected devmap CLI spawn %q in %v", s, spawns)
		}
	}
	if mcpSpawns != 1 {
		t.Fatalf("expected 1 warm devmap mcp process spawn, got %d: %v", mcpSpawns, spawns)
	}
	if statusSpawns > 1 {
		t.Fatalf("expected at most 1 memoized devmap status CLI spawn, got %d: %v", statusSpawns, spawns)
	}

	// Verify top-16 cap on Neighbors.
	if enrich.NeighborTargetsQueried != MaxEnrichNeighborTargets || !enrich.Truncated {
		t.Fatalf("expected capped neighbors (16), got %d truncated=%t", enrich.NeighborTargetsQueried, enrich.Truncated)
	}
	if len(enrich.BrokenCallers) != 1 || enrich.BrokenCallers[0].Count != 1 || enrich.BrokenCallers[0].CallerFile != "cmd/main.go" {
		t.Fatalf("unexpected broken callers: %+v", enrich.BrokenCallers)
	}
	if len(enrich.CrossModuleDeps) != 1 || enrich.CrossModuleDeps[0].SourceModule != "pkg" || enrich.CrossModuleDeps[0].TargetModule != "util" {
		t.Fatalf("unexpected cross-module deps: %+v", enrich.CrossModuleDeps)
	}
	// Dead symbols filtered strictly to changed files (unrelated repo debt excluded).
	if len(enrich.DeadSymbols) != 1 || enrich.DeadSymbols[0].FilePath != "pkg/a.go" || enrich.DeadSymbols[0].Count != 1 {
		t.Fatalf("unexpected dead symbols: %+v", enrich.DeadSymbols)
	}

	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a.go", "pkg/unparseable.go"}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, BlastDetail: BlastDetailPaths, Enrichment: enrich,
	})
	if rep.Outcome != OutcomeSuccess || rep.ExitCode != ExitPass {
		t.Fatalf("enrichment notices must not degrade verdict: outcome=%s exit=%d degraded=%+v", rep.Outcome, rep.ExitCode, rep.Degraded)
	}
	if rep.Blast.ChangedLinesTotal != 210 || rep.Blast.DeletionOnlySeeds != 1 || len(rep.Blast.Modules) != 2 || len(rep.Blast.Files) != 2 {
		t.Fatalf("unexpected BlastQualification: %+v", rep.Blast)
	}
	if len(rep.Blast.Seeds) != 0 {
		t.Fatalf("paths mode must not populate Blast.Seeds: %+v", rep.Blast.Seeds)
	}

	rendered, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatalf("RenderScrubbed: %v", err)
	}

	// Verify zero symbol names, zero unrelated debt, and zero owner emails leak in paths mode!
	for _, forbidden := range []string{
		"SECRET_SYM_", "BROKEN_TARGET_SYM", "BROKEN_CALLER_SYM",
		"DEAD_CHANGED_SYM", "UNRELATED_DEBT_SYM", "alice.private@example.com",
	} {
		if strings.Contains(rendered.Markdown, forbidden) {
			t.Errorf("paths-mode Markdown leaked %q:\n%s", forbidden, rendered.Markdown)
		}
		if strings.Contains(string(rendered.JSON), forbidden) {
			t.Errorf("paths-mode JSON leaked %q:\n%s", forbidden, rendered.JSON)
		}
		if strings.Contains(string(rendered.SARIF), forbidden) {
			t.Errorf("paths-mode SARIF leaked %q", forbidden)
		}
	}

	// Verify expected collapsible section and tables are rendered.
	for _, want := range []string{
		StickyMarker + "\n",
		"<details>",
		"Call-Graph &amp; Blast-Radius Diff",
		"#### Module Blast Radius",
		"`stale`",
		"#### Affected Test Files",
		"`pkg/a_test.go`",
		"#### Broken Callers (Preview)",
		"#### 1-Hop Call-Graph Neighbors",
		"#### Cross-Module Dependencies",
		"#### Newly Dead Symbols in Changed Files",
		"graph_enrich_capped",
		"graph_preview_unavailable",
	} {
		if !strings.Contains(rendered.Markdown, want) {
			t.Errorf("Markdown missing expected section %q:\n%s", want, rendered.Markdown)
		}
	}
	if len(rendered.Markdown) >= MaxCommentBytes {
		t.Fatalf("Markdown exceeded cap: %d", len(rendered.Markdown))
	}
}

func TestEnrichGraphSymbolsModeAndHostileEscaping(t *testing.T) {
	root := t.TempDir()
	dm := makeWarmEnrichClient(t, root, "", "")
	defer func() { _ = dm.Close() }()

	b := enrichedBlastFixture()
	// Add a hostile symbol name to test escaping in symbols mode.
	b.Seeds[19].QualifiedName = "pkg/a.go::Hostile`<script>`|::error::pwn"

	enrich := EnrichGraph(context.Background(), EnrichInput{
		Client:  dm,
		Blast:   b,
		Detail:  BlastDetailSymbols,
		Budget:  2000,
		Timeout: 10 * time.Second,
		ReadBaseFile: func(_ context.Context, repoPath string) (string, error) {
			return "package pkg\nfunc Run() {}\n", nil
		},
	})
	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a.go", "pkg/unparseable.go"}
	rep := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, BlastDetail: BlastDetailSymbols, Enrichment: enrich,
	})

	md := RenderMarkdown(rep)
	if !strings.Contains(md, "DEAD_CHANGED_SYM") || !strings.Contains(md, "BROKEN_TARGET_SYM") {
		t.Fatalf("symbols mode should render symbol names:\n%s", md)
	}
	// Owner email must STILL never appear even in symbols mode.
	if strings.Contains(md, "alice.private@example.com") {
		t.Fatalf("symbols mode leaked owner email:\n%s", md)
	}
	// Hostile characters in symbol names must be escaped.
	for _, forbidden := range []string{"<script>", "::error::pwn", "UNRELATED_DEBT_SYM"} {
		if strings.Contains(md, forbidden) {
			t.Errorf("symbols mode emitted unescaped/forbidden %q:\n%s", forbidden, md)
		}
	}
}

func TestEnrichFailuresAndTimeoutsNeverWeakenFailClosedVerdict(t *testing.T) {
	root := t.TempDir()
	b := enrichedBlastFixture()
	rng := cleanRange()
	rng.ChangedFiles = []string{"pkg/a.go", "pkg/unparseable.go"}

	// 1. Failing enrichment queries on a blocking PR still produce OutcomeFailure / ExitFail.
	dmFail := makeWarmEnrichClient(t, root, "", "fail-all")
	defer func() { _ = dmFail.Close() }()
	enrichFail := EnrichGraph(context.Background(), EnrichInput{
		Client:  dmFail,
		Blast:   b,
		Detail:  BlastDetailPaths,
		Timeout: 5 * time.Second,
		ReadBaseFile: func(_ context.Context, _ string) (string, error) {
			return "package pkg\n", nil
		},
	})
	if len(enrichFail.Notices) == 0 {
		t.Fatal("expected failure notices from failed enrichment")
	}

	f := "pkg/a.go"
	ln := 1
	rngBlock := rng
	rngBlock.Status = "blocked"
	rngBlock.Passed = false
	rngBlock.BlockingGapCount = 1
	rngBlock.Gaps = []verify.Gap{{ID: "GAP-1", Severity: "high", GapType: "stub_detected", Blocking: true, File: &f, Line: &ln}}

	repBlock := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rngBlock, Blast: b, Enrichment: enrichFail,
	})
	if repBlock.Outcome != OutcomeFailure || repBlock.ExitCode != ExitFail {
		t.Fatalf("failed enrichment must not mask blocking verdict: %+v", repBlock)
	}

	// 2. Timed-out enrichment emits NoticeGraphEnrichTimeout and leaves clean PR passing.
	dmSlow := makeWarmEnrichClient(t, root, "", "slow")
	defer func() { _ = dmSlow.Close() }()
	enrichSlow := EnrichGraph(context.Background(), EnrichInput{
		Client:  dmSlow,
		Blast:   b,
		Detail:  BlastDetailPaths,
		Timeout: 100 * time.Millisecond,
		ReadBaseFile: func(_ context.Context, _ string) (string, error) {
			return "package pkg\n", nil
		},
	})
	hasTimeoutNotice := false
	for _, n := range enrichSlow.Notices {
		if n.Code == NoticeGraphEnrichTimeout {
			hasTimeoutNotice = true
			break
		}
	}
	if !hasTimeoutNotice || !enrichSlow.Truncated {
		t.Fatalf("expected timeout notice and Truncated=true, got %+v", enrichSlow.Notices)
	}
	repClean := Evaluate(EvalInput{
		Mode: "enforce", BaseSHA: testBase, HeadSHA: testHead, MergeBaseSHA: testBase,
		Range: rng, Blast: b, Enrichment: enrichSlow,
	})
	if repClean.Outcome != OutcomeSuccess || repClean.ExitCode != ExitPass || len(repClean.Degraded) != 0 {
		t.Fatalf("timed-out enrichment must not degrade clean PR: outcome=%s exit=%d degraded=%+v", repClean.Outcome, repClean.ExitCode, repClean.Degraded)
	}
}
