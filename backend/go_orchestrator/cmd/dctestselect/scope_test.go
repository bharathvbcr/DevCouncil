package main

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// scope is what lets a pull request skip the full suite, so every plan it
// cannot trust must send the run to the full suite (exit 1), and only a usable,
// non-empty, not-everything selection may skip it (exit 0).
func TestScopeSkipsTheFullSuiteOnlyForAUsableNarrowSelection(t *testing.T) {
	dir := t.TempDir()
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	noArgv := Selected{Command: Command{Display: "empty", Dir: "."}, Units: []Unit{{Kind: "go", Pkg: "p"}}}
	blast := func(kinds ...string) *BlastSummary {
		b := &BlastSummary{Complete: len(kinds) == 0, Unavailable: []json.RawMessage{}, Unattributed: []BlastUnattributedSummary{}}
		for _, k := range kinds {
			b.Unavailable = append(b.Unavailable, json.RawMessage(`{"kind":"`+k+`","depth":3}`))
		}
		return b
	}
	blastWithUnattrib := func(unattrib []BlastUnattributedSummary, kinds ...string) *BlastSummary {
		b := blast(kinds...)
		b.Unattributed = unattrib
		return b
	}
	narrow := func(b *BlastSummary) Plan {
		return Plan{Schema: planSchema, Blast: b, Selected: []Selected{sel}, Full: []Command{helper("ok")}}
	}
	deferred := narrow(blast())
	deferred.DeferredFull = []string{"go"}
	outsideOnly := []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol"}}
	plans := map[string]any{
		"narrow": narrow(blast()),
		// Benign incomplete blasts: owners_unavailable and outside_every_symbol only.
		"owners-only":                  narrow(blast("owners_unavailable")),
		"unattributed":                 narrow(blastWithUnattrib(outsideOnly, "change_unattributed", "owners_unavailable")),
		"deferred-full":                deferred,
		"impact-capped":                narrow(blastWithUnattrib(outsideOnly, "change_unattributed", "impact_incomplete")),
		"tests-capped":                 narrow(blast("affected_tests_incomplete")),
		"partial-coverage":             narrow(blast("partial_coverage")),
		"changed-files-capped":         narrow(blast("changed_files_capped")),
		"unknown-unavailable":          narrow(blast("future_unavailable_kind")),
		"empty-unavailable-kind":       narrow(&BlastSummary{Complete: false, Unavailable: []json.RawMessage{json.RawMessage(`{}`)}}),
		"unexplained-incomplete":       narrow(&BlastSummary{Complete: false, Unavailable: []json.RawMessage{}, Unattributed: []BlastUnattributedSummary{}}),
		"unattributed-missing-details": narrow(blast("change_unattributed", "owners_unavailable")),
		"unattributed-without-kind":    narrow(&BlastSummary{Complete: false, Unavailable: []json.RawMessage{}, Unattributed: outsideOnly}),
		"unattributed-missing-path":    narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "", Reason: "outside_every_symbol"}}, "change_unattributed")),
		"basis-mismatch":               narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "basis_mismatch"}}, "change_unattributed")),
		"content-unavailable":          narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "content_unavailable"}}, "change_unattributed")),
		"beyond-end-of-file":           narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "beyond_end_of_file"}}, "change_unattributed")),
		"no-post-image-deleted":        narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/gone.rs", Reason: "no_post_image_lines", Status: "deleted"}}, "change_unattributed")),
		"no-post-image-binary":         narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "assets/logo.png", Reason: "no_post_image_lines", Status: "binary"}}, "change_unattributed")),
		"no-post-image-other":          narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "no_post_image_lines"}}, "change_unattributed")),
		"file-not-indexed":             narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/new.rs", Reason: "file_not_indexed"}}, "change_unattributed")),
		"file-renamed":                 narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/new.rs", Reason: "file_renamed"}}, "change_unattributed")),
		"unknown-unattributed":         narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "future_unattributed_reason"}}, "change_unattributed")),
		"mixed-outside-and-failure":    narrow(blastWithUnattrib([]BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol"}, {Path: "rust/ca/src/b.rs", Reason: "basis_mismatch"}}, "change_unattributed")),
		"no-blast":                     narrow(nil),
		"bad-limit":                    narrow(&BlastSummary{Unavailable: []json.RawMessage{json.RawMessage(`"not an object"`)}}),
		"everything":                   Plan{Schema: planSchema, Everything: true, Selected: []Selected{}, Full: []Command{helper("ok")}},
		"empty":                        Plan{Schema: planSchema, Selected: []Selected{}, Full: []Command{helper("ok")}},
		"no-argv":                      Plan{Schema: planSchema, Blast: blast(), Selected: []Selected{noArgv}, Full: []Command{helper("ok")}},
		"no-full":                      Plan{Schema: planSchema, Blast: blast(), Selected: []Selected{sel}},
		"schema":                       Plan{Schema: planSchema + 1, Blast: blast(), Selected: []Selected{sel}, Full: []Command{helper("ok")}},
	}
	for name, p := range plans {
		if err := writeAtomic(filepath.Join(dir, name+".json"), p); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(dir, "garbage.json"), []byte("{not json"), 0o644); err != nil {
		t.Fatal(err)
	}
	cases := []struct {
		plan string
		code int
		says string
	}{
		{"narrow", 0, "stands in for the full suite"},
		{"owners-only", 0, "stands in for the full suite"},
		{"unattributed", 0, "stands in for the full suite"},
		{"deferred-full", 1, "deferred full suite(s) (go)"},
		{"impact-capped", 1, "impact_incomplete"},
		{"tests-capped", 1, "affected_tests_incomplete"},
		{"partial-coverage", 1, "partial_coverage"},
		{"changed-files-capped", 1, "unrecognized limit (changed_files_capped)"},
		{"unknown-unavailable", 1, "unrecognized limit (future_unavailable_kind)"},
		{"empty-unavailable-kind", 1, "could not be read"},
		{"unexplained-incomplete", 1, "complete=false without an explained cause"},
		{"unattributed-missing-details", 1, "change_unattributed and unattributed entries disagree"},
		{"unattributed-without-kind", 1, "change_unattributed and unattributed entries disagree"},
		{"unattributed-missing-path", 1, "missing its path"},
		{"basis-mismatch", 1, "basis_mismatch"},
		{"content-unavailable", 1, "content_unavailable"},
		{"beyond-end-of-file", 1, "beyond_end_of_file"},
		{"no-post-image-deleted", 1, "no_post_image_lines"},
		{"no-post-image-binary", 1, "no_post_image_lines"},
		{"no-post-image-other", 1, "no_post_image_lines"},
		{"file-not-indexed", 1, "file_not_indexed"},
		{"file-renamed", 1, "file_renamed"},
		{"unknown-unattributed", 1, "future_unattributed_reason"},
		{"mixed-outside-and-failure", 1, "basis_mismatch"},
		{"no-blast", 1, "no blast summary"},
		{"bad-limit", 1, "could not be read"},
		{"everything", 1, "the selection is everything"},
		{"empty", 1, "the selection is empty"},
		{"no-argv", 1, "has no argv"},
		{"no-full", 1, "the plan is unusable"},
		{"schema", 1, "the plan is unusable"},
		{"garbage", 1, "the plan is unusable"},
		{"missing", 1, "the plan is unusable"},
	}
	for _, c := range cases {
		var out, errs bytes.Buffer
		code := run(context.Background(), []string{"scope", "--plan", filepath.Join(dir, c.plan+".json")}, &out, &errs)
		if code != c.code {
			t.Errorf("%s: exit %d, want %d (stdout %q, stderr %q)", c.plan, code, c.code, out.String(), errs.String())
		}
		if !strings.Contains(out.String(), c.says) {
			t.Errorf("%s: stdout %q does not say %q", c.plan, out.String(), c.says)
		}
	}
}

// End-to-end BuildPlan -> plan.json -> scope: when BuildPlan drops a full Go
// command beside a Rust subset (either from a mixed Rust+Go change or from
// crossProcess widening), scope must exit 1 so pull requests do not skip the
// full suite and run zero Go tests. A narrow mixed subset still exits 0.
func TestScopeForcesFullSuiteWhenBuildPlanDefersFullGoBesideARustSubset(t *testing.T) {
	dir := t.TempDir()

	mixedFullGo := inputs(
		withChanged("rust/ca/src/engine.rs", "go/lib/l.go"),
		withSeed("rust/ca/src/engine.rs", "run"),
		withSeed("go/lib/l.go", "L"),
	)
	mixedFullGo.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/lib", Dir: "go/lib", GoFiles: []string{"go/lib/l.go"}, TestFiles: []string{"go/lib/l_test.go"}},
		{ImportPath: module + "/top", Dir: "go/top", TestFiles: []string{"go/top/t_test.go"}, Imports: []string{module + "/lib", "testing"}},
	}}

	crossProcessFullGo := inputs(
		withChanged("rust/devmap-cli/src/main.rs"),
		withSeed("rust/devmap-cli/src/main.rs", "main"),
	)
	crossProcessFullGo.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/drv", Dir: "go/drv", TestFiles: []string{"go/drv/d_test.go"}, Imports: []string{module + "/testsupport", "testing"}},
		{ImportPath: module + "/viadevmap", Dir: "go/viadevmap", TestFiles: []string{"go/viadevmap/v_test.go"}, Imports: []string{module + "/dc/devmap"}},
		{ImportPath: module + "/testsupport", Dir: "go/testsupport", GoFiles: []string{"go/testsupport/t.go"}},
	}}

	narrowMixed := inputs(
		withChanged("rust/ca/src/engine.rs", "go/pkga/a.go"),
		withSeed("rust/ca/src/engine.rs", "run"),
		withSeed("go/pkga/a.go", "A"),
	)

	cases := []struct {
		name         string
		in           Inputs
		wantDeferred []string
		wantCode     int
		wantSays     string
	}{
		{
			name:         "mixed-rust-and-full-go",
			in:           mixedFullGo,
			wantDeferred: []string{"go"},
			wantCode:     1,
			wantSays:     "deferred full suite(s) (go)",
		},
		{
			name:         "cross-process-full-go",
			in:           crossProcessFullGo,
			wantDeferred: []string{"go"},
			wantCode:     1,
			wantSays:     "deferred full suite(s) (go)",
		},
		{
			name:         "narrow-mixed-subset",
			in:           narrowMixed,
			wantDeferred: nil,
			wantCode:     0,
			wantSays:     "stands in for the full suite",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			p := BuildPlan(tc.in)
			if p.Everything {
				t.Fatalf("expected non-everything plan, got Everything=true (widened=%v)", p.Widened)
			}
			if len(p.DeferredFull) != len(tc.wantDeferred) {
				t.Fatalf("DeferredFull = %v, want %v", p.DeferredFull, tc.wantDeferred)
			}
			for i := range tc.wantDeferred {
				if p.DeferredFull[i] != tc.wantDeferred[i] {
					t.Fatalf("DeferredFull = %v, want %v", p.DeferredFull, tc.wantDeferred)
				}
			}
			planPath := filepath.Join(dir, tc.name+".json")
			if err := writeAtomic(planPath, p); err != nil {
				t.Fatal(err)
			}
			var out, errs bytes.Buffer
			code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs)
			if code != tc.wantCode {
				t.Fatalf("scope exit %d, want %d (stdout %q, stderr %q)", code, tc.wantCode, out.String(), errs.String())
			}
			if !strings.Contains(out.String(), tc.wantSays) {
				t.Errorf("scope stdout %q does not contain %q", out.String(), tc.wantSays)
			}
		})
	}
}

// A usage error is exit 2, which the workflow also reads as "run the full suite".
func TestScopeRefusesStrayArgumentsWithExitTwo(t *testing.T) {
	var out, errs bytes.Buffer
	if code := run(context.Background(), []string{"scope", "--plan", "p.json", "extra"}, &out, &errs); code != 2 {
		t.Errorf("exit %d, want 2", code)
	}
	if code := run(context.Background(), []string{"scope", "--no-such-flag"}, &out, &errs); code != 2 {
		t.Errorf("exit %d, want 2", code)
	}
}

func TestScopeRoundTripsBuildPlanForBenignAndFailureBlasts(t *testing.T) {
	dir := t.TempDir()

	benign := inputs(
		withChanged("rust/ca/src/lib.rs"),
		withUnattributed("rust/ca/src/lib.rs", "outside_every_symbol"),
		withTests("rust/ca/src/engine.rs"),
	)
	benign.Blast.Unavailable = append(benign.Blast.Unavailable, devmap.BlastUnavailable{
		Kind: "owners_unavailable",
		Raw:  []byte(`{"kind":"owners_unavailable"}`),
	})

	integrityFail := inputs(
		withChanged("rust/ca/src/lib.rs"),
		withUnattributed("rust/ca/src/lib.rs", "basis_mismatch"),
		withTests("rust/ca/src/engine.rs"),
	)

	unexplained := inputs(
		withChanged("rust/ca/src/engine.rs"),
		withTests("rust/ca/src/engine.rs"),
	)
	unexplained.Blast.Complete = false

	cases := []struct {
		name           string
		in             Inputs
		wantEverything bool
		wantCode       int
		wantSays       string
	}{
		{"benign-outside-every-symbol", benign, false, 0, "stands in for the full suite"},
		{"integrity-basis-mismatch", integrityFail, true, 1, "the selection is everything"},
		{"unexplained-incomplete", unexplained, true, 1, "the selection is everything"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			p := BuildPlan(tc.in)
			if p.Everything != tc.wantEverything {
				t.Fatalf("Everything = %t, want %t (widened=%v)", p.Everything, tc.wantEverything, p.Widened)
			}
			planPath := filepath.Join(dir, tc.name+".json")
			if err := writeAtomic(planPath, p); err != nil {
				t.Fatal(err)
			}
			var out, errs bytes.Buffer
			code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs)
			if code != tc.wantCode {
				t.Fatalf("scope exit %d, want %d (stdout %q, stderr %q)", code, tc.wantCode, out.String(), errs.String())
			}
			if !strings.Contains(out.String(), tc.wantSays) {
				t.Errorf("scope stdout %q does not contain %q", out.String(), tc.wantSays)
			}
		})
	}

	// Older plan.json without the "unattributed" field:
	// - clean complete blast still loads and exits 0 (backward compatible)
	// - change_unattributed without unattributed field fails closed with exit 1
	stripUnattributed := func(p Plan) []byte {
		raw, err := json.Marshal(p)
		if err != nil {
			t.Fatal(err)
		}
		var doc map[string]any
		if err := json.Unmarshal(raw, &doc); err != nil {
			t.Fatal(err)
		}
		delete(doc["blast"].(map[string]any), "unattributed")
		out, err := json.Marshal(doc)
		if err != nil {
			t.Fatal(err)
		}
		return out
	}
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	legacyClean := stripUnattributed(Plan{
		Schema:   planSchema,
		Blast:    &BlastSummary{Change: "a..b", Complete: true, Unavailable: []json.RawMessage{}, Seeds: []string{"s"}, SeedsTotal: 1, TestsTotal: 1},
		Selected: []Selected{sel},
		Full:     []Command{helper("ok")},
	})
	legacyUnattrib := stripUnattributed(Plan{
		Schema: planSchema,
		Blast: &BlastSummary{
			Change:      "a..b",
			Complete:    false,
			Unavailable: []json.RawMessage{json.RawMessage(`{"kind":"change_unattributed"}`)},
			Seeds:       []string{"s"},
			SeedsTotal:  1,
			TestsTotal:  1,
		},
		Selected: []Selected{sel},
		Full:     []Command{helper("ok")},
	})

	for _, tc := range []struct {
		name     string
		body     []byte
		wantCode int
		wantSays string
	}{
		{"legacy-clean", legacyClean, 0, "stands in for the full suite"},
		{"legacy-change-unattributed-no-details", legacyUnattrib, 1, "change_unattributed and unattributed entries disagree"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			planPath := filepath.Join(dir, tc.name+".json")
			if err := os.WriteFile(planPath, tc.body, 0o644); err != nil {
				t.Fatal(err)
			}
			var out, errs bytes.Buffer
			code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs)
			if code != tc.wantCode {
				t.Fatalf("scope exit %d, want %d (stdout %q, stderr %q)", code, tc.wantCode, out.String(), errs.String())
			}
			if !strings.Contains(out.String(), tc.wantSays) {
				t.Errorf("scope stdout %q does not contain %q", out.String(), tc.wantSays)
			}
		})
	}
}

func TestScopeHandlesBenignNonSymbolKindUnattributed(t *testing.T) {
	dir := t.TempDir()
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	makePlan := func(b *BlastSummary) Plan {
		return Plan{Schema: planSchema, Blast: b, Selected: []Selected{sel}, Full: []Command{helper("ok")}}
	}

	cases := []struct {
		name     string
		plan     Plan
		wantCode int
		wantSays string
	}{
		{
			name: "benign-whitespace",
			plan: makePlan(&BlastSummary{
				Complete:     true,
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "whitespace"}},
			}),
			wantCode: 0,
			wantSays: "stands in for the full suite",
		},
		{
			name: "benign-comment",
			plan: makePlan(&BlastSummary{
				Complete:     true,
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "comment"}},
			}),
			wantCode: 0,
			wantSays: "stands in for the full suite",
		},
		{
			name: "benign-seeded-import",
			plan: makePlan(&BlastSummary{
				Complete:     true,
				SeedsTotal:   1,
				Seeds:        []string{"rust/ca/src/lib.rs::run"},
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "import"}},
			}),
			wantCode: 0,
			wantSays: "stands in for the full suite",
		},
		{
			name: "unseeded-import-fails-closed",
			plan: makePlan(&BlastSummary{
				Complete:     true,
				SeedsTotal:   0,
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "import"}},
			}),
			wantCode: 1,
			wantSays: "change_unattributed and unattributed entries disagree",
		},
		{
			name: "unknown-non-symbol-kind-fails-closed",
			plan: makePlan(&BlastSummary{
				Complete:     true,
				SeedsTotal:   1,
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "future_kind"}},
			}),
			wantCode: 1,
			wantSays: "change_unattributed and unattributed entries disagree",
		},
		{
			name: "mixed-benign-and-non-benign-outside-passes",
			plan: makePlan(&BlastSummary{
				Complete:    false,
				SeedsTotal:  1,
				Unavailable: []json.RawMessage{json.RawMessage(`{"kind":"change_unattributed"}`)},
				Unattributed: []BlastUnattributedSummary{
					{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "comment"},
					{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol"},
				},
			}),
			wantCode: 0,
			wantSays: "stands in for the full suite",
		},
		{
			name: "benign-only-with-complete-false-fails-closed",
			plan: makePlan(&BlastSummary{
				Complete:     false,
				SeedsTotal:   1,
				Unavailable:  []json.RawMessage{},
				Unattributed: []BlastUnattributedSummary{{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol", NonSymbolKind: "whitespace"}},
			}),
			wantCode: 1,
			wantSays: "complete=false without an explained cause",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			planPath := filepath.Join(dir, tc.name+".json")
			if err := writeAtomic(planPath, tc.plan); err != nil {
				t.Fatal(err)
			}
			var out, errs bytes.Buffer
			code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs)
			if code != tc.wantCode {
				t.Fatalf("scope exit %d, want %d (stdout %q, stderr %q)", code, tc.wantCode, out.String(), errs.String())
			}
			if !strings.Contains(out.String(), tc.wantSays) {
				t.Errorf("scope stdout %q does not contain %q", out.String(), tc.wantSays)
			}
		})
	}

	// End-to-end BuildPlan -> plan.json -> scope preserves non_symbol_kind for seeded import.
	in := inputs(
		withChanged("rust/ca/src/engine.rs"),
		withSeed("rust/ca/src/engine.rs", "run"),
		withTests("rust/ca/src/engine.rs"),
	)
	in.Blast.Complete = true
	in.Blast.Unattributed = []devmap.BlastUnattributed{
		{Path: "rust/ca/src/engine.rs", Reason: "outside_every_symbol", NonSymbolKind: "import"},
	}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("BuildPlan escalated benign seeded import to Everything=true (widened=%v)", p.Widened)
	}
	if len(p.Blast.Unattributed) != 1 || p.Blast.Unattributed[0].NonSymbolKind != "import" {
		t.Fatalf("Blast.Unattributed = %+v, want NonSymbolKind=import preserved", p.Blast.Unattributed)
	}
	planPath := filepath.Join(dir, "roundtrip-seeded-import.json")
	if err := writeAtomic(planPath, p); err != nil {
		t.Fatal(err)
	}
	var out, errs bytes.Buffer
	if code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs); code != 0 {
		t.Fatalf("roundtrip scope exit %d, want 0 (stdout %q, stderr %q)", code, out.String(), errs.String())
	}
}

// The reason explains why the full suite runs; it never changes that it does,
// whatever the producer wrote there.
func TestScopeNamesTheProducersReasonForACap(t *testing.T) {
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	for name, tc := range map[string]struct{ raw, want string }{
		"impact":     {`{"kind":"impact_incomplete","depth":3,"reached":9,"reason":"stopped at depth 3"}`, "(impact_incomplete: stopped at depth 3)"},
		"tests":      {`{"kind":"affected_tests_incomplete","found":1,"reason":"node cap"}`, "(affected_tests_incomplete: node cap)"},
		"none":       {`{"kind":"impact_incomplete","depth":3,"reached":9}`, "(impact_incomplete)"},
		"not-string": {`{"kind":"impact_incomplete","reason":["complete"]}`, "(impact_incomplete)"},
		"multi-line": {`{"kind":"impact_incomplete","reason":"a\n::error::b"}`, "(impact_incomplete: a ::error::b)"},
	} {
		t.Run(name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "plan.json")
			if err := writeAtomic(path, Plan{
				Schema:   planSchema,
				Blast:    &BlastSummary{Unavailable: []json.RawMessage{json.RawMessage(tc.raw)}},
				Selected: []Selected{sel}, Full: []Command{helper("ok")},
			}); err != nil {
				t.Fatal(err)
			}
			var stdout, stderr bytes.Buffer
			if code := run(context.Background(), []string{"scope", "--plan", path}, &stdout, &stderr); code != 1 {
				t.Errorf("exit %d, want 1", code)
			}
			if out := stdout.String(); !strings.Contains(out, tc.want) || strings.Count(out, "\n") != 1 {
				t.Errorf("stdout %q, want one line holding %q", out, tc.want)
			}
		})
	}
}
