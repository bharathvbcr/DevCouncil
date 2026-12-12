package main

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// scope is what lets a pull request skip the full suite, so every plan it
// cannot trust must send the run to the full suite (exit 1), and only a usable,
// non-empty, not-everything selection may skip it (exit 0).
func TestScopeSkipsTheFullSuiteOnlyForAUsableNarrowSelection(t *testing.T) {
	dir := t.TempDir()
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	noArgv := Selected{Command: Command{Display: "empty", Dir: "."}, Units: []Unit{{Kind: "go", Pkg: "p"}}}
	blast := func(kinds ...string) *BlastSummary {
		b := &BlastSummary{Complete: len(kinds) == 0, Unavailable: []json.RawMessage{}}
		for _, k := range kinds {
			b.Unavailable = append(b.Unavailable, json.RawMessage(`{"kind":"`+k+`","depth":3}`))
		}
		return b
	}
	narrow := func(b *BlastSummary) Plan {
		return Plan{Schema: planSchema, Blast: b, Selected: []Selected{sel}, Full: []Command{helper("ok")}}
	}
	plans := map[string]any{
		"narrow": narrow(blast()),
		// A change outside any symbol is widened to its owner, not a lower bound.
		"unattributed":  narrow(blast("change_unattributed", "owners_unavailable")),
		"impact-capped": narrow(blast("change_unattributed", "impact_incomplete")),
		"tests-capped":  narrow(blast("affected_tests_incomplete")),
		"no-blast":      narrow(nil),
		"bad-limit":     narrow(&BlastSummary{Unavailable: []json.RawMessage{json.RawMessage(`"not an object"`)}}),
		"everything":    Plan{Schema: planSchema, Everything: true, Selected: []Selected{}, Full: []Command{helper("ok")}},
		"empty":         Plan{Schema: planSchema, Selected: []Selected{}, Full: []Command{helper("ok")}},
		"no-argv":       Plan{Schema: planSchema, Blast: blast(), Selected: []Selected{noArgv}, Full: []Command{helper("ok")}},
		"no-full":       Plan{Schema: planSchema, Blast: blast(), Selected: []Selected{sel}},
		"schema":        Plan{Schema: planSchema + 1, Blast: blast(), Selected: []Selected{sel}, Full: []Command{helper("ok")}},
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
		{"unattributed", 0, "stands in for the full suite"},
		{"impact-capped", 1, "impact_incomplete"},
		{"tests-capped", 1, "affected_tests_incomplete"},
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

func TestScopeFailsClosedAndNamesEveryStructuredIncompletenessReason(t *testing.T) {
	dir := t.TempDir()
	sel := Selected{Command: helper("ok"), Units: []Unit{{Kind: "go", Pkg: "p"}}}
	reasons := []string{
		"depth_capped",
		"node_capped",
		"token_budget",
		"unmatched_targets",
		"coverage_gap",
		"resolution_unavailable",
	}
	for _, kind := range []string{"impact_incomplete", "affected_tests_incomplete"} {
		for _, reason := range reasons {
			name := kind + "-" + reason
			raw := json.RawMessage(`{"kind":"` + kind + `","depth":3,"reached":10,"found":1,"reasons":["` + reason + `"]}`)
			p := Plan{
				Schema:   planSchema,
				Blast:    &BlastSummary{Complete: false, Unavailable: []json.RawMessage{raw}},
				Selected: []Selected{sel},
				Full:     []Command{helper("ok")},
			}
			planPath := filepath.Join(dir, name+".json")
			if err := writeAtomic(planPath, p); err != nil {
				t.Fatal(err)
			}
			var out, errs bytes.Buffer
			code := run(context.Background(), []string{"scope", "--plan", planPath}, &out, &errs)
			if code != 1 {
				t.Errorf("%s: exit %d, want 1 (stdout=%q stderr=%q)", name, code, out.String(), errs.String())
			}
			if !strings.Contains(out.String(), kind) || !strings.Contains(out.String(), reason) {
				t.Errorf("%s: stdout %q must name both %q and %q", name, out.String(), kind, reason)
			}
		}
	}
}
