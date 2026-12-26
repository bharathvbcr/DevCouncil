package prslice

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcgrep"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

const (
	testBaseSHA = "1111111111111111111111111111111111111111"
	testHeadSHA = "2222222222222222222222222222222222222222"
)

type fakeDevMapClient struct {
	statuses       []*devmap.Status
	statusIdx      int
	blast          *devmap.Blast
	blastErr       error
	exploreHandler func(call int, q devmap.AdvancedQuery) (devmap.AdvancedResult, error)
	exploreCalls   []devmap.AdvancedQuery
	closed         bool
}

func (f *fakeDevMapClient) Status(_ context.Context) (*devmap.Status, error) {
	if len(f.statuses) == 0 {
		return nil, errors.New("no status configured")
	}
	idx := f.statusIdx
	if idx >= len(f.statuses) {
		idx = len(f.statuses) - 1
	}
	f.statusIdx++
	return f.statuses[idx], nil
}

func (f *fakeDevMapClient) Blast(_ context.Context, _ string) (*devmap.Blast, error) {
	if f.blastErr != nil {
		return nil, f.blastErr
	}
	return f.blast, nil
}

func (f *fakeDevMapClient) Advanced(_ context.Context, q devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
	call := len(f.exploreCalls)
	f.exploreCalls = append(f.exploreCalls, q)
	if f.exploreHandler != nil {
		return f.exploreHandler(call, q)
	}
	return devmap.AdvancedResult{}, errors.New("no explore handler")
}

func (f *fakeDevMapClient) Close() error {
	f.closed = true
	return nil
}

func healthyStatus(dbPath string, gen int) *devmap.Status {
	return &devmap.Status{
		DBPath:                dbPath,
		GenerationID:          gen,
		NodeCount:             100,
		EdgeCount:             250,
		IsFresh:               true,
		HostContractVersion:   1,
		SchemaVersion:         19,
		ExpectedSchemaVersion: 19,
		SchemaRelation:        "current",
		ReaderReady:           true,
		QueryReady:            true,
		Capabilities:          map[string]any{"explore": true},
	}
}

func makeExploreJSON(defs []map[string]any) json.RawMessage {
	payload := map[string]any{
		"query": "test",
		"limit": 20,
		"definitions": map[string]any{
			"items":       defs,
			"resolution":  "Available",
			"shown":       len(defs),
			"total":       len(defs),
			"hidden":      0,
			"truncated":   false,
			"tokens_used": 50,
		},
		"blast_radius": map[string]any{
			"layers": map[string]any{
				"items":       []any{},
				"resolution":  "Available",
				"shown":       0,
				"total":       0,
				"hidden":      0,
				"truncated":   false,
				"tokens_used": 0,
			},
		},
		"budget": map[string]any{},
	}
	raw, _ := json.Marshal(payload)
	return raw
}

func TestAssembleSmallPR(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 42)
	diffText := strings.Join([]string{
		"diff --git a/pkg/auth/token.go b/pkg/auth/token.go",
		"--- a/pkg/auth/token.go",
		"+++ b/pkg/auth/token.go",
		"@@ -10,4 +10,6 @@ func Verify(tok string) error {",
		" \tif tok == \"\" {",
		"-\t\treturn nil",
		"+\t\treturn errors.New(\"empty token\")",
		"+\t}",
		"+\tif len(tok) < 8 {",
		"+\t\treturn errors.New(\"short token\")",
		" \t}",
	}, "\n")

	client := &fakeDevMapClient{
		statuses: []*devmap.Status{status},
		blast: &devmap.Blast{
			Change:   testBaseSHA + ".." + testHeadSHA,
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "pkg/auth/token.go", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: "pkg/auth/token.go", QualifiedName: "pkg/auth/token.go::Verify", StartLine: 10, EndLine: 20},
			},
		},
		exploreHandler: func(_ int, q devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
			return devmap.AdvancedResult{
				Index: status,
				Data: makeExploreJSON([]map[string]any{
					{
						"id":             "pkg/auth/token.go::Verify",
						"symbol_name":    "Verify",
						"qualified_name": "pkg/auth/token.go::Verify",
						"file_path":      "pkg/auth/token.go",
						"kind":           "function",
						"span":           []int{10, 20},
						"source":         "func Verify(tok string) error { return nil }",
						"callers": map[string]any{
							"items": []map[string]any{
								{
									"source_file":   "pkg/http/handler.go",
									"source_symbol": "HandleRequest",
									"target_file":   "pkg/auth/token.go",
									"target_symbol": "Verify",
									"edge_kind":     "call",
									"confidence":    0.95,
								},
							},
						},
					},
				}),
			}, nil
		},
	}

	slice, err := Assemble(context.Background(), client, Options{
		BaseSHA:     testBaseSHA,
		HeadSHA:     testHeadSHA,
		TokenBudget: 2000,
	}, devcouncil.DiffResult{
		OK:          true,
		Files:       []devcouncil.DiffFile{{Path: "pkg/auth/token.go", Status: "M", Additions: 4, Deletions: 1}},
		UnifiedDiff: diffText,
	})
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	if slice.Schema != SchemaVersion {
		t.Fatalf("schema = %q, want %q", slice.Schema, SchemaVersion)
	}
	if slice.Truncated {
		t.Fatalf("small PR should not be truncated: %+v", slice)
	}
	if slice.TokensUsed <= 0 || slice.TokensUsed > slice.TokenBudget {
		t.Fatalf("tokens_used = %d out of bounds (budget=%d)", slice.TokensUsed, slice.TokenBudget)
	}
	if slice.Shown != 3 || slice.Hidden != 0 || slice.Total != 3 {
		t.Fatalf("counts = (shown=%d, hidden=%d, total=%d), want (3, 0, 3)", slice.Shown, slice.Hidden, slice.Total)
	}
	if slice.Explore.Attempted != 1 || slice.Explore.OmittedSeeds != 0 {
		t.Fatalf("explore summary = %+v", slice.Explore)
	}
	prompt := slice.RenderPrompt()
	if !strings.Contains(prompt, "pkg/auth/token.go") || !strings.Contains(prompt, "HandleRequest") {
		t.Fatalf("rendered prompt missing expected context:\n%s", prompt)
	}
}

func TestAssembleMediumPRRespectsTightTokenBudget(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 9)

	var diffParts []string
	var seeds []devmap.BlastSeed
	for i := 0; i < 6; i++ {
		path := fmt.Sprintf("pkg/mod%d/service.go", i)
		body := strings.Repeat(fmt.Sprintf("+\tline%d := %q\n", i, strings.Repeat("x", 80)), 4)
		diffParts = append(diffParts, fmt.Sprintf("diff --git a/%s b/%s\n--- a/%s\n+++ b/%s\n@@ -1,2 +1,6 @@\n%s", path, path, path, path, body))
		seeds = append(seeds, devmap.BlastSeed{
			FilePath:      path,
			QualifiedName: fmt.Sprintf("%s::Run%d", path, i),
			StartLine:     1,
			EndLine:       10,
		})
	}

	client := &fakeDevMapClient{
		statuses: []*devmap.Status{status},
		blast: &devmap.Blast{
			Change: testBaseSHA + ".." + testHeadSHA,
			Seeds:  seeds,
		},
		exploreHandler: func(call int, q devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
			return devmap.AdvancedResult{
				Index: status,
				Data: makeExploreJSON([]map[string]any{
					{
						"id":             q.Query,
						"symbol_name":    fmt.Sprintf("Run%d", call),
						"qualified_name": q.Query,
						"file_path":      fmt.Sprintf("pkg/mod%d/service.go", call),
						"kind":           "function",
						"span":           []int{1, 10},
						"source":         strings.Repeat("func body() { doWork() }\n", 12),
						"callers": map[string]any{
							"items": []map[string]any{
								{
									"source_file":   fmt.Sprintf("pkg/caller%d/main.go", call),
									"source_symbol": fmt.Sprintf("Call%d", call),
									"target_file":   fmt.Sprintf("pkg/mod%d/service.go", call),
									"target_symbol": fmt.Sprintf("Run%d", call),
									"edge_kind":     "call",
									"confidence":    0.9,
								},
							},
						},
					},
				}),
			}, nil
		},
	}

	budget := 350
	slice, err := Assemble(context.Background(), client, Options{
		BaseSHA:         testBaseSHA,
		HeadSHA:         testHeadSHA,
		TokenBudget:     budget,
		MaxExploreCalls: 6,
	}, devcouncil.DiffResult{
		OK:          true,
		UnifiedDiff: strings.Join(diffParts, "\n"),
	})
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	if slice.TokensUsed > budget {
		t.Fatalf("tokens_used %d exceeded budget %d", slice.TokensUsed, budget)
	}
	if !slice.Truncated {
		t.Fatalf("expected tight budget to mark slice truncated")
	}
	if slice.Shown+slice.Hidden != slice.Total {
		t.Fatalf("shown(%d) + hidden(%d) != total(%d)", slice.Shown, slice.Hidden, slice.Total)
	}
	if slice.Hidden == 0 {
		t.Fatalf("expected some items hidden under tight budget %d", budget)
	}
	// Verify both diff hunks and callers/definitions got representation under balanced budget.
	if slice.DiffSummary.Shown == 0 {
		t.Fatalf("expected at least one diff hunk packed")
	}
}

func TestAssembleLargeTruncatedSweepRanksByChangedLinesAndCapsExplore(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 100)

	// Construct a large PR touching 50 symbols with varying changed-line counts.
	var diffParts []string
	var seeds []devmap.BlastSeed
	for i := 1; i <= 50; i++ {
		path := fmt.Sprintf("pkg/sweep/file_%02d.go", i)
		// Symbol i has i changed lines so rank order is 50, 49, ..., 1.
		var lines []string
		for l := 0; l < i; l++ {
			lines = append(lines, fmt.Sprintf("+\tx%d := %d", l, i))
		}
		diffParts = append(diffParts, fmt.Sprintf("diff --git a/%s b/%s\n--- a/%s\n+++ b/%s\n@@ -1,1 +1,%d @@\n%s",
			path, path, path, path, i, strings.Join(lines, "\n")))
		seeds = append(seeds, devmap.BlastSeed{
			FilePath:      path,
			QualifiedName: fmt.Sprintf("%s::Sym%02d", path, i),
			StartLine:     1,
			EndLine:       i + 5,
		})
	}

	client := &fakeDevMapClient{
		statuses: []*devmap.Status{status},
		blast: &devmap.Blast{
			Change: testBaseSHA + ".." + testHeadSHA,
			Seeds:  seeds,
		},
		exploreHandler: func(_ int, q devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
			return devmap.AdvancedResult{
				Index: status,
				Data: makeExploreJSON([]map[string]any{
					{
						"id":             q.Query,
						"symbol_name":    q.Query,
						"qualified_name": q.Query,
						"file_path":      strings.Split(q.Query, "::")[0],
						"kind":           "function",
						"span":           []int{1, 10},
						"source":         "func Sym() {}",
						"callers":        map[string]any{"items": []any{}},
					},
				}),
			}, nil
		},
	}

	const exploreCap = 8
	const tokenBudget = 6000
	slice, err := Assemble(context.Background(), client, Options{
		BaseSHA:         testBaseSHA,
		HeadSHA:         testHeadSHA,
		TokenBudget:     tokenBudget,
		MaxExploreCalls: exploreCap,
	}, devcouncil.DiffResult{
		OK:          true,
		UnifiedDiff: strings.Join(diffParts, "\n"),
	})
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	if len(client.exploreCalls) != exploreCap {
		t.Fatalf("explore calls = %d, want cap %d", len(client.exploreCalls), exploreCap)
	}
	// Top-ranked seed must be Sym50 (50 changed lines), down to Sym43.
	if client.exploreCalls[0].Query != "pkg/sweep/file_50.go::Sym50" {
		t.Fatalf("first explored seed = %q, want Sym50", client.exploreCalls[0].Query)
	}
	if client.exploreCalls[exploreCap-1].Query != "pkg/sweep/file_43.go::Sym43" {
		t.Fatalf("last explored seed = %q, want Sym43", client.exploreCalls[exploreCap-1].Query)
	}
	if slice.Explore.TotalSeeds != 50 || slice.Explore.Attempted != exploreCap || slice.Explore.OmittedSeeds != 42 {
		t.Fatalf("explore summary = %+v, want total=50 attempted=%d omitted=42", slice.Explore, exploreCap)
	}
	if len(slice.OmittedSeedNames) != 42 {
		t.Fatalf("omitted_seed_names len = %d, want 42", len(slice.OmittedSeedNames))
	}
	if !slice.Truncated {
		t.Fatalf("expected truncated=true when seeds are omitted")
	}
	if slice.TokensUsed > tokenBudget {
		t.Fatalf("tokens_used %d exceeded budget %d", slice.TokensUsed, tokenBudget)
	}
	// Remaining files beyond the explore cap must still have raw diff hunks included.
	if slice.DiffSummary.Shown <= exploreCap {
		t.Fatalf("expected raw diff hunks for remaining files beyond explore cap; got diff shown=%d", slice.DiffSummary.Shown)
	}
}

func TestAssembleFailsClosedOnGenerationDrift(t *testing.T) {
	status1 := healthyStatus("/tmp/idx/devmap.sqlite", 7)
	status2 := healthyStatus("/tmp/idx/devmap.sqlite", 8)

	t.Run("drift between blast and explore", func(t *testing.T) {
		client := &fakeDevMapClient{
			statuses: []*devmap.Status{status1, status1},
			blast: &devmap.Blast{
				Change: testBaseSHA + ".." + testHeadSHA,
				Seeds:  []devmap.BlastSeed{{FilePath: "a.go", QualifiedName: "a.go::F", StartLine: 1, EndLine: 5}},
			},
			exploreHandler: func(_ int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
				return devmap.AdvancedResult{Index: status2, Data: makeExploreJSON(nil)}, nil
			},
		}
		_, err := Assemble(context.Background(), client, Options{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA}, devcouncil.DiffResult{OK: true})
		var se *SliceError
		if !errors.As(err, &se) || se.Code != ErrCodeIndexDrift {
			t.Fatalf("err = %v, want SliceError(%s)", err, ErrCodeIndexDrift)
		}
		if se.ExpectedGenerationID != 7 || se.ActualGenerationID != 8 {
			t.Fatalf("drift details = expected %d actual %d", se.ExpectedGenerationID, se.ActualGenerationID)
		}
	})

	t.Run("drift during blast", func(t *testing.T) {
		client := &fakeDevMapClient{
			statuses: []*devmap.Status{status1, status2},
			blast:    &devmap.Blast{Change: testBaseSHA + ".." + testHeadSHA},
		}
		_, err := Assemble(context.Background(), client, Options{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA}, devcouncil.DiffResult{OK: true})
		var se *SliceError
		if !errors.As(err, &se) || se.Code != ErrCodeIndexDrift {
			t.Fatalf("err = %v, want SliceError(%s)", err, ErrCodeIndexDrift)
		}
	})

	t.Run("db path change between explore calls", func(t *testing.T) {
		otherDB := healthyStatus("/tmp/other/devmap.sqlite", 7)
		client := &fakeDevMapClient{
			statuses: []*devmap.Status{status1, status1},
			blast: &devmap.Blast{
				Change: testBaseSHA + ".." + testHeadSHA,
				Seeds: []devmap.BlastSeed{
					{FilePath: "a.go", QualifiedName: "a.go::F1", StartLine: 1, EndLine: 5},
					{FilePath: "b.go", QualifiedName: "b.go::F2", StartLine: 1, EndLine: 5},
				},
			},
			exploreHandler: func(call int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
				if call == 0 {
					return devmap.AdvancedResult{Index: status1, Data: makeExploreJSON(nil)}, nil
				}
				return devmap.AdvancedResult{Index: otherDB, Data: makeExploreJSON(nil)}, nil
			},
		}
		_, err := Assemble(context.Background(), client, Options{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA}, devcouncil.DiffResult{OK: true})
		var se *SliceError
		if !errors.As(err, &se) || se.Code != ErrCodeIndexDrift {
			t.Fatalf("err = %v, want SliceError(%s)", err, ErrCodeIndexDrift)
		}
		if se.ExpectedDBPath != status1.DBPath || se.ActualDBPath != otherDB.DBPath {
			t.Fatalf("db drift details = expected %q actual %q", se.ExpectedDBPath, se.ActualDBPath)
		}
	})
}

func TestAssembleFailsClosedOnHeadSHAMismatch(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 5)
	wrongHead := "3333333333333333333333333333333333333333"
	client := &fakeDevMapClient{
		statuses: []*devmap.Status{status, status},
		blast:    &devmap.Blast{Change: testBaseSHA + ".." + wrongHead},
	}
	_, err := Assemble(context.Background(), client, Options{
		BaseSHA: testBaseSHA,
		HeadSHA: testHeadSHA,
	}, devcouncil.DiffResult{OK: true})
	var se *SliceError
	if !errors.As(err, &se) || se.Code != ErrCodeHeadMismatch {
		t.Fatalf("err = %v, want SliceError(%s)", err, ErrCodeHeadMismatch)
	}
	if se.ExpectedHeadSHA != testHeadSHA || se.ActualHeadSHA != wrongHead {
		t.Fatalf("head mismatch details = expected %q actual %q", se.ExpectedHeadSHA, se.ActualHeadSHA)
	}
}

func TestEnsureBinaryOutsideRepoFailsClosed(t *testing.T) {
	repo := t.TempDir()
	inside := filepath.Join(repo, "bin", "devmap")
	if err := os.MkdirAll(filepath.Dir(inside), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(inside, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	err := EnsureBinaryOutsideRepo(repo, inside)
	var se *SliceError
	if !errors.As(err, &se) || se.Code != ErrCodeBinaryInsideRepo {
		t.Fatalf("err = %v, want SliceError(%s)", err, ErrCodeBinaryInsideRepo)
	}

	outside := filepath.Join(t.TempDir(), "devmap")
	if err := os.WriteFile(outside, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := EnsureBinaryOutsideRepo(repo, outside); err != nil {
		t.Fatalf("outside binary rejected: %v", err)
	}
}

func TestDeduplicationAndDeterminism(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 12)
	dupDef := map[string]any{
		"id":             "pkg/core.go::Shared",
		"symbol_name":    "Shared",
		"qualified_name": "pkg/core.go::Shared",
		"file_path":      "pkg/core.go",
		"kind":           "function",
		"span":           []int{1, 10},
		"source":         "func Shared() int { return 42 }",
		"callers": map[string]any{
			"items": []map[string]any{
				{
					"source_file":   "pkg/app.go",
					"source_symbol": "Main",
					"target_file":   "pkg/core.go",
					"target_symbol": "Shared",
					"edge_kind":     "call",
					"confidence":    0.9,
				},
			},
		},
	}

	makeClient := func() *fakeDevMapClient {
		return &fakeDevMapClient{
			statuses: []*devmap.Status{status},
			blast: &devmap.Blast{
				Change: testBaseSHA + ".." + testHeadSHA,
				Seeds: []devmap.BlastSeed{
					{FilePath: "pkg/core.go", QualifiedName: "pkg/core.go::A", StartLine: 1, EndLine: 5},
					{FilePath: "pkg/core.go", QualifiedName: "pkg/core.go::B", StartLine: 6, EndLine: 10},
				},
			},
			exploreHandler: func(_ int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
				// Both explore calls return the same definition and caller edge.
				return devmap.AdvancedResult{Index: status, Data: makeExploreJSON([]map[string]any{dupDef})}, nil
			},
		}
	}

	s1, err := Assemble(context.Background(), makeClient(), Options{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, TokenBudget: 2000}, devcouncil.DiffResult{OK: true})
	if err != nil {
		t.Fatalf("first Assemble failed: %v", err)
	}
	s2, err := Assemble(context.Background(), makeClient(), Options{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, TokenBudget: 2000}, devcouncil.DiffResult{OK: true})
	if err != nil {
		t.Fatalf("second Assemble failed: %v", err)
	}
	if len(s1.Definitions) != 1 || len(s1.Callers) != 1 {
		t.Fatalf("dedup failed: defs=%d callers=%d, want 1 and 1", len(s1.Definitions), len(s1.Callers))
	}
	j1, _ := json.Marshal(s1)
	j2, _ := json.Marshal(s2)
	if string(j1) != string(j2) {
		t.Fatalf("non-deterministic JSON output:\n%s\nvs\n%s", j1, j2)
	}
	if s1.RenderPrompt() != s2.RenderPrompt() {
		t.Fatalf("non-deterministic prompt rendering")
	}
}

func TestSecretPathsAreWithheld(t *testing.T) {
	rawDiff := strings.Join([]string{
		"diff --git a/.env b/.env",
		"--- /dev/null",
		"+++ b/.env",
		"@@ -0,0 +1,1 @@",
		"+API_KEY=super-secret-value",
		"diff --git a/app.go b/app.go",
		"--- a/app.go",
		"+++ b/app.go",
		"@@ -1,1 +1,2 @@",
		" package app",
		"+var X = 1",
	}, "\n")
	hunks := ParseUnifiedDiff(rawDiff)
	if len(hunks) != 1 || hunks[0].FilePath != "app.go" {
		t.Fatalf("expected only app.go hunk, got %+v", hunks)
	}
	if strings.Contains(hunks[0].Body, "super-secret-value") {
		t.Fatalf("secret leaked into parsed hunk")
	}
}

func TestParseUnifiedDiffKeepsHeaderLikeBodyLines(t *testing.T) {
	rawDiff := strings.Join([]string{
		"diff --git a/q.sql b/q.sql",
		"--- a/q.sql",
		"+++ b/q.sql",
		"@@ -1,3 +1,3 @@",
		" select 1;",
		"--- drop table users",
		"+++ b/evil.go",
		" select 2;",
		"@@ -20 +20,2 @@ select 9;",
		" select 3;",
		"+select 4;",
		"\\ No newline at end of file",
		"diff --git a/z.go b/z.go",
		"--- a/z.go",
		"+++ b/z.go",
		"@@ -1 +0,0 @@",
		"-package z",
		"",
	}, "\n")
	hunks := ParseUnifiedDiff(rawDiff)
	type want struct {
		path, body           string
		additions, deletions int
	}
	wants := []want{
		{"q.sql", " select 1;\n--- drop table users\n+++ b/evil.go\n select 2;", 1, 1},
		{"q.sql", " select 3;\n+select 4;\n\\ No newline at end of file", 1, 0},
		{"z.go", "-package z", 0, 1},
	}
	if len(hunks) != len(wants) {
		t.Fatalf("got %d hunks, want %d: %+v", len(hunks), len(wants), hunks)
	}
	for i, w := range wants {
		if h := hunks[i]; (want{h.FilePath, h.Body, h.Additions, h.Deletions}) != w {
			t.Errorf("hunk %d = %s +%d -%d %q, want %+v", i, h.FilePath, h.Additions, h.Deletions, h.Body, w)
		}
	}
	seed := devmap.BlastSeed{StartLine: 1, EndLine: 3}
	if got := countSeedChangedLines(seed, hunks[:1], 0); got != 2 {
		t.Errorf("changed lines in the seed = %d, want 2", got)
	}
}

// A hunk cut short by a truncated diff must not swallow the next file.
func TestParseUnifiedDiffResyncsAfterShortHunk(t *testing.T) {
	hunks := ParseUnifiedDiff("diff --git a/a.go b/a.go\n--- a/a.go\n+++ b/a.go\n@@ -1,5 +1,6 @@\n+x\n" +
		"diff --git a/b.go b/b.go\n--- a/b.go\n+++ b/b.go\n@@ -1 +1 @@\n-y\n+z\n")
	if len(hunks) != 2 || hunks[0].FilePath != "a.go" || hunks[1].FilePath != "b.go" || hunks[1].Additions != 1 || hunks[1].Deletions != 1 {
		t.Fatalf("got %+v", hunks)
	}
}

func TestAssembleFromRepoWithWarmFakeDevMap(t *testing.T) {
	testsupport.RequireShellFakes(t)
	// Create a real ephemeral git repository with two commits.
	repo := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repo
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
			"GIT_CONFIG_GLOBAL=/dev/null",
			"GIT_CONFIG_NOSYSTEM=1",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init")
	if err := os.WriteFile(filepath.Join(repo, "calc.go"), []byte("package calc\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "calc.go")
	runGit("commit", "-m", "initial")
	baseSHA := runGit("rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(repo, "calc.go"), []byte("package calc\n\nfunc Add(a, b int) int {\n\tif a < 0 {\n\t\treturn b\n\t}\n\treturn a + b\n}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "calc.go")
	runGit("commit", "-m", "guard negative a")
	headSHA := runGit("rev-parse", "HEAD")

	// Write a fake devmap binary OUTSIDE repo that supports CLI (status, blast, explore).
	binDir := t.TempDir()
	fakeBin := filepath.Join(binDir, "devmap")
	script := fmt.Sprintf(`#!/bin/sh
case "$*" in
  *status*)
    printf '{"host_contract_version":4,"schema_version":19,"expected_schema_version":19,"schema_relation":"current","reader_ready":true,"query_ready":true,"db_path":"/tmp/test.sqlite","generation_id":3,"node_count":5,"edge_count":4,"is_fresh":true,"capabilities":{"explore":true}}\n'
    ;;
  *blast*)
    printf '{"change":"%s..%s","complete":true,"changed_files":[{"path":"calc.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"calc.go","qualified_name":"calc.go::Add","start_line":3,"end_line":8}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}\n'
    ;;
  *explore*)
    printf '{"query":"calc.go::Add","limit":20,"definitions":{"items":[{"id":"calc.go::Add","symbol_name":"Add","qualified_name":"calc.go::Add","file_path":"calc.go","kind":"function","span":[3,8],"source":"func Add(a, b int) int { return a + b }","callers":{"items":[{"source_file":"main.go","source_symbol":"main","target_file":"calc.go","target_symbol":"Add","edge_kind":"call","confidence":1.0}]}}],"resolution":"Available","shown":1,"total":1,"hidden":0,"truncated":false,"tokens_used":25},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":0}},"budget":{}}\n'
    ;;
  *mcp*)
    exit 1
    ;;
esac
`, baseSHA, headSHA)
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	slice, err := AssembleFromRepo(context.Background(), fakeBin, repo, Options{
		BaseSHA:     baseSHA,
		TokenBudget: 2000,
	})
	if err != nil {
		t.Fatalf("AssembleFromRepo failed: %v", err)
	}
	if slice.Index.HeadSHA != headSHA {
		t.Fatalf("head = %q, want %q", slice.Index.HeadSHA, headSHA)
	}
	if slice.Index.GenerationID != 3 || slice.Index.DBPath != "/tmp/test.sqlite" {
		t.Fatalf("unexpected index identity: %+v", slice.Index)
	}
	if slice.DiffSummary.Shown != 1 || slice.DefinitionsSummary.Shown != 1 || slice.CallersSummary.Shown != 1 {
		t.Fatalf("unexpected summaries: diff=%+v defs=%+v callers=%+v",
			slice.DiffSummary, slice.DefinitionsSummary, slice.CallersSummary)
	}
}

func TestAssembleRejectsInvalidOptions(t *testing.T) {
	client := &fakeDevMapClient{
		statuses: []*devmap.Status{healthyStatus("/tmp/idx/devmap.sqlite", 1)},
		blast:    &devmap.Blast{Change: testBaseSHA + ".." + testHeadSHA},
	}
	cases := map[string]Options{
		"empty base":            {BaseSHA: ""},
		"flag-like base":        {BaseSHA: "--all"},
		"short head sha":        {BaseSHA: testBaseSHA, HeadSHA: "abc123"},
		"negative token budget": {BaseSHA: testBaseSHA, TokenBudget: -10},
		"explore cap too large": {BaseSHA: testBaseSHA, MaxExploreCalls: HardMaxExploreCalls + 1},
		"negative explore cap":  {BaseSHA: testBaseSHA, MaxExploreCalls: -1},
		"invalid depth":         {BaseSHA: testBaseSHA, ExploreDepth: 65},
		"invalid confidence":    {BaseSHA: testBaseSHA, MinConfidence: 1.5},
	}
	for name, opts := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := Assemble(context.Background(), client, opts, devcouncil.DiffResult{OK: true})
			var se *SliceError
			if !errors.As(err, &se) || se.Code != ErrCodeInvalidInput {
				t.Fatalf("case %q: err = %v, want SliceError(%s)", name, err, ErrCodeInvalidInput)
			}
		})
	}
}

func TestAssemblePopulatesGraphCompletenessAndRendersWarning(t *testing.T) {
	diffText := strings.Join([]string{
		"diff --git a/pkg/auth/token.go b/pkg/auth/token.go",
		"--- a/pkg/auth/token.go",
		"+++ b/pkg/auth/token.go",
		"@@ -10,2 +10,3 @@ func Verify(tok string) error {",
		" \tif tok == \"\" {",
		"+\t\treturn errors.New(\"empty\")",
		" \t}",
	}, "\n")

	t.Run("complete_blast_and_explore_omits_warning", func(t *testing.T) {
		status := healthyStatus("/tmp/idx/devmap.sqlite", 10)
		client := &fakeDevMapClient{
			statuses: []*devmap.Status{status},
			blast: &devmap.Blast{
				Change:   testBaseSHA + ".." + testHeadSHA,
				Complete: true,
				Seeds: []devmap.BlastSeed{
					{FilePath: "pkg/auth/token.go", QualifiedName: "pkg/auth/token.go::Verify", StartLine: 10, EndLine: 20},
				},
			},
			exploreHandler: func(_ int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
				return devmap.AdvancedResult{
					Index: status,
					Data: makeExploreJSON([]map[string]any{
						{
							"id":             "pkg/auth/token.go::Verify",
							"symbol_name":    "Verify",
							"qualified_name": "pkg/auth/token.go::Verify",
							"file_path":      "pkg/auth/token.go",
							"kind":           "function",
							"span":           []int{10, 20},
							"source":         "func Verify(tok string) error { return nil }",
							"callers":        map[string]any{"items": []any{}, "hidden": 0, "truncated": false},
						},
					}),
				}, nil
			},
		}
		slice, err := Assemble(context.Background(), client, Options{
			BaseSHA:     testBaseSHA,
			HeadSHA:     testHeadSHA,
			TokenBudget: 2000,
		}, devcouncil.DiffResult{OK: true, UnifiedDiff: diffText})
		if err != nil {
			t.Fatalf("Assemble: %v", err)
		}
		if !slice.GraphCompleteness.Complete || !slice.GraphCompleteness.BlastComplete {
			t.Fatalf("expected complete GraphCompleteness, got %+v", slice.GraphCompleteness)
		}
		if strings.Contains(slice.RenderPrompt(), "Warning: DevMap graph context is incomplete") {
			t.Fatalf("complete slice should not render incomplete warning:\n%s", slice.RenderPrompt())
		}
	})

	t.Run("incomplete_blast_and_explore_signals_populate_metadata_and_warning", func(t *testing.T) {
		status := healthyStatus("/tmp/idx/devmap.sqlite", 11)
		client := &fakeDevMapClient{
			statuses: []*devmap.Status{status},
			blast: &devmap.Blast{
				Change:   testBaseSHA + ".." + testHeadSHA,
				Complete: false,
				Seeds: []devmap.BlastSeed{
					{FilePath: "pkg/auth/token.go", QualifiedName: "pkg/auth/token.go::Verify", StartLine: 10, EndLine: 20},
				},
				Unavailable: []devmap.BlastUnavailable{
					{Kind: "partial_coverage"},
					{Kind: "impact_incomplete"},
				},
			},
			exploreHandler: func(_ int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
				payload := map[string]any{
					"query":    "pkg/auth/token.go::Verify",
					"limit":    20,
					"stale":    true,
					"degraded": []string{"partial_parse"},
					"definitions": map[string]any{
						"items": []map[string]any{
							{
								"id":             "pkg/auth/token.go::Verify",
								"symbol_name":    "Verify",
								"qualified_name": "pkg/auth/token.go::Verify",
								"file_path":      "pkg/auth/token.go",
								"kind":           "function",
								"span":           []int{10, 20},
								"source":         "func Verify(tok string) error { return nil }",
								"callers": map[string]any{
									"items":           []any{},
									"hidden":          3,
									"truncated":       true,
									"walk_incomplete": "depth cap reached",
								},
							},
						},
						"shown":     1,
						"total":     1,
						"hidden":    0,
						"truncated": false,
					},
					"blast_radius": map[string]any{
						"layers": map[string]any{
							"items":     []any{},
							"hidden":    2,
							"truncated": true,
						},
					},
				}
				raw, _ := json.Marshal(payload)
				return devmap.AdvancedResult{Index: status, Data: raw}, nil
			},
		}
		slice, err := Assemble(context.Background(), client, Options{
			BaseSHA:     testBaseSHA,
			HeadSHA:     testHeadSHA,
			TokenBudget: 2000,
		}, devcouncil.DiffResult{OK: true, UnifiedDiff: diffText})
		if err != nil {
			t.Fatalf("Assemble: %v", err)
		}
		gc := slice.GraphCompleteness
		if gc.Complete {
			t.Fatalf("expected GraphCompleteness.Complete=false, got %+v", gc)
		}
		if gc.BlastComplete {
			t.Fatalf("expected BlastComplete=false, got %+v", gc)
		}
		if !gc.ExploreWalkIncomplete || !gc.ExploreTruncated || gc.ExploreHidden != 5 || !gc.ExploreStale {
			t.Fatalf("unexpected explore completeness flags: %+v", gc)
		}
		if len(gc.ExploreDegraded) != 1 || gc.ExploreDegraded[0] != "partial_parse" {
			t.Fatalf("ExploreDegraded = %v, want [partial_parse]", gc.ExploreDegraded)
		}
		if len(gc.BlastSignals) != 2 || gc.BlastSignals[0] != "impact_incomplete" || gc.BlastSignals[1] != "partial_coverage" {
			t.Fatalf("BlastSignals = %v, want [impact_incomplete partial_coverage]", gc.BlastSignals)
		}

		// Verify JSON additive serialization round-trip.
		encoded, err := json.Marshal(slice)
		if err != nil {
			t.Fatalf("marshal slice: %v", err)
		}
		var decoded Slice
		if err := json.Unmarshal(encoded, &decoded); err != nil {
			t.Fatalf("unmarshal slice: %v", err)
		}
		if decoded.GraphCompleteness.Complete || decoded.GraphCompleteness.ExploreHidden != 5 {
			t.Fatalf("round-tripped GraphCompleteness mismatch: %+v", decoded.GraphCompleteness)
		}

		prompt := slice.RenderPrompt()
		for _, want := range []string{
			"Warning: DevMap graph context is incomplete",
			"blast:impact_incomplete",
			"blast:partial_coverage",
			"explore:walk_incomplete",
			"explore:truncated",
			"explore:hidden",
			"explore:stale",
			"explore:degraded:partial_parse",
		} {
			if !strings.Contains(prompt, want) {
				t.Fatalf("RenderPrompt missing %q:\n%s", want, prompt)
			}
		}
	})

	t.Run("unexplained_blast_incomplete_and_unattributed_mismatch", func(t *testing.T) {
		status := healthyStatus("/tmp/idx/devmap.sqlite", 12)
		for _, tc := range []struct {
			name   string
			blast  *devmap.Blast
			signal string
		}{
			{
				name:   "unexplained_complete_false",
				blast:  &devmap.Blast{Change: testBaseSHA + ".." + testHeadSHA, Complete: false},
				signal: "blast:incomplete_unexplained",
			},
			{
				name: "unattributed_mismatch",
				blast: &devmap.Blast{
					Change:      testBaseSHA + ".." + testHeadSHA,
					Complete:    false,
					Unavailable: []devmap.BlastUnavailable{{Kind: "change_unattributed"}},
				},
				signal: "blast:unattributed_mismatch",
			},
			{
				name: "result_truncated",
				blast: &devmap.Blast{
					Change:     testBaseSHA + ".." + testHeadSHA,
					Complete:   true,
					Truncation: &devmap.BlastTruncation{ArraysTotal: 1, Arrays: []devmap.BlastTruncatedArray{{Pointer: "/seeds", Kept: 0, Total: 9}}},
				},
				signal: "blast:result_truncated",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				client := &fakeDevMapClient{
					statuses: []*devmap.Status{status},
					blast:    tc.blast,
				}
				slice, err := Assemble(context.Background(), client, Options{
					BaseSHA:     testBaseSHA,
					HeadSHA:     testHeadSHA,
					TokenBudget: 2000,
				}, devcouncil.DiffResult{OK: true, UnifiedDiff: diffText})
				if err != nil {
					t.Fatalf("Assemble: %v", err)
				}
				if slice.GraphCompleteness.Complete || slice.GraphCompleteness.BlastComplete {
					t.Fatalf("expected incomplete blast, got %+v", slice.GraphCompleteness)
				}
				if !strings.Contains(slice.RenderPrompt(), tc.signal) {
					t.Fatalf("RenderPrompt missing %q:\n%s", tc.signal, slice.RenderPrompt())
				}
			})
		}
	})
}

type fakeSliceGrepSearcher struct {
	matches []dcgrep.Match
}

func (f *fakeSliceGrepSearcher) Search(_ context.Context, _ dcgrep.Request) (*dcgrep.Result, error) {
	return &dcgrep.Result{OK: true, Matches: f.matches}, nil
}

func TestAssembleCompletenessEnvelopeAndLexicalFallback(t *testing.T) {
	status := healthyStatus("/tmp/idx/devmap.sqlite", 55)
	diffText := strings.Join([]string{
		"diff --git a/pkg/auth/token.go b/pkg/auth/token.go",
		"--- a/pkg/auth/token.go",
		"+++ b/pkg/auth/token.go",
		"@@ -10,3 +10,4 @@ func VerifyToken(tok string) error {",
		"+\tif tok == \"\" { return errors.New(\"empty\") }",
	}, "\n")

	client := &fakeDevMapClient{
		statuses: []*devmap.Status{status},
		blast: &devmap.Blast{
			Change:   testBaseSHA + ".." + testHeadSHA,
			Complete: false,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "pkg/auth/token.go", Status: "modified"},
			},
			Seeds: []devmap.BlastSeed{
				{FilePath: "pkg/auth/token.go", QualifiedName: "pkg/auth/token.go::VerifyToken", StartLine: 10, EndLine: 20},
			},
			Unavailable: []devmap.BlastUnavailable{
				{Kind: "partial_coverage"},
			},
		},
		exploreHandler: func(_ int, _ devmap.AdvancedQuery) (devmap.AdvancedResult, error) {
			raw, _ := json.Marshal(map[string]any{
				"definitions": map[string]any{
					"items": []map[string]any{
						{
							"id":             "def-1",
							"symbol_name":    "VerifyToken",
							"qualified_name": "pkg/auth/token.go::VerifyToken",
							"file_path":      "pkg/auth/token.go",
							"kind":           "function",
							"span":           []int{10, 20},
							"source":         "func VerifyToken(tok string) error { return nil }",
							"callers": map[string]any{
								"items":           []any{},
								"walk_incomplete": "depth cap reached",
							},
						},
					},
					"resolution":  "Available",
					"shown":       1,
					"total":       2,
					"hidden":      1,
					"truncated":   true,
					"stale":       true,
					"tokens_used": 20,
				},
				"blast_radius": map[string]any{
					"layers": map[string]any{
						"items":       []any{},
						"resolution":  "Available",
						"shown":       0,
						"total":       0,
						"hidden":      0,
						"truncated":   false,
						"tokens_used": 0,
					},
				},
			})
			return devmap.AdvancedResult{Data: raw, Index: status}, nil
		},
	}

	grepFake := &fakeSliceGrepSearcher{
		matches: []dcgrep.Match{
			{Path: ".env.local", LineNumber: 3, Line: "VerifyToken=topsecret"},
			{Path: "pkg/http/middleware.go", LineNumber: 88, Line: "VerifyToken(hdr)"},
		},
	}

	slice, err := Assemble(context.Background(), client, Options{
		BaseSHA:      testBaseSHA,
		HeadSHA:      testHeadSHA,
		GrepSearcher: grepFake,
		LexicalFallback: devmap.LexicalFallbackOptions{
			MaxHits: 5,
		},
	}, devcouncil.DiffResult{
		OK:          true,
		UnifiedDiff: diffText,
	})
	if err != nil {
		t.Fatalf("Assemble failed: %v", err)
	}
	env := slice.CompletenessEnvelope
	if env.SchemaVersion != devmap.CompletenessEnvelopeSchemaVersion {
		t.Fatalf("SchemaVersion = %d, want %d", env.SchemaVersion, devmap.CompletenessEnvelopeSchemaVersion)
	}
	if env.Complete {
		t.Fatalf("expected Complete=false, got %+v", env)
	}
	if !env.IsWalkIncomplete() || !env.Truncated || !env.Stale {
		t.Fatalf("expected WalkIncomplete+Truncated+Stale, got %+v", env)
	}
	if len(slice.LexicalFallback) != 1 {
		t.Fatalf("expected 1 redacted lexical fallback hit, got %+v", slice.LexicalFallback)
	}
	hit := slice.LexicalFallback[0]
	if hit.FilePath != "pkg/http/middleware.go" || hit.Strength != devmap.StrengthDerived {
		t.Fatalf("unexpected lexical fallback hit: %+v", hit)
	}
	prompt := slice.RenderPrompt()
	if !strings.Contains(prompt, "Completeness: complete=false") || !strings.Contains(prompt, "Lexical Fallback References") {
		t.Fatalf("expected prompt to include completeness notice and lexical fallback section:\n%s", prompt)
	}
	if strings.Contains(prompt, ".env.local") {
		t.Fatalf("secret path leaked into rendered prompt:\n%s", prompt)
	}
}
