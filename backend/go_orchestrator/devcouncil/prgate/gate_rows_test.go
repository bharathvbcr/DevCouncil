package prgate

import (
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func diffCheckJSON(t *testing.T, fields string) *devmap.DiffCheck {
	t.Helper()
	dc := &devmap.DiffCheck{BaseSHA: testBase, HeadSHA: testHead, Complete: true, FilesTotal: 1, FilesChecked: 1}
	if err := json.Unmarshal([]byte("{"+fields+"}"), dc); err != nil {
		t.Fatal(err)
	}
	return dc
}

func previewOf(symbols ...devmap.PreviewSymbol) []PreviewCheckResult {
	return []PreviewCheckResult{{Path: "pkg/a.go", Report: &devmap.PreviewReport{
		FilePath: "pkg/a.go", ParseStatus: "Clean", DeltaAvailable: true, FileIsIndexed: true,
		ComparedAgainst: "disk", Symbols: symbols,
	}}}
}

func checkStatus(t *testing.T, rep Report, name string) CheckStatus {
	t.Helper()
	for _, c := range rep.Checks {
		if c.Name == name {
			return c
		}
	}
	return CheckStatus{}
}

// Answers for another range, or from a run that stopped, are not a clean bill.
// What they do report stays: it was found.
func TestADiffCheckThatDidNotCoverTheRangeDegrades(t *testing.T) {
	for fields, code := range map[string]string{
		`"base_sha": "` + strings.Repeat("9", 40) + `"`: DiffCheckDegBaseMismatch,
		`"base_sha": ""`:    DiffCheckDegBaseMismatch,
		`"cancelled": true`: DiffCheckDegIncomplete,
	} {
		in := minimalCleanEvalInput()
		in.DiffCheck = diffCheckJSON(t, fields)
		rep := Evaluate(in)
		if rep.ExitCode != ExitError || len(rep.Degraded) != 1 || rep.Degraded[0].Code != code {
			t.Errorf("%s: exit=%d degraded=%+v", fields, rep.ExitCode, rep.Degraded)
		}
		if c := checkStatus(t, rep, "devmap_diff_check"); c.Status != verify.CheckStatusNotRun {
			t.Errorf("%s: devmap_diff_check = %+v", fields, c)
		}
		in.DiffCheck = diffCheckJSON(t, fields+`, "findings": [{"kind": "breaking_symbol_removed", "path": "pkg/a.go"}]`)
		rep = Evaluate(in)
		if rep.ExitCode != ExitFail || len(rep.Findings) != 1 || len(rep.Degraded) != 1 {
			t.Errorf("%s with a finding: exit=%d %+v %+v", fields, rep.ExitCode, rep.Findings, rep.Degraded)
		}
		if c := checkStatus(t, rep, "devmap_diff_check"); c.Status != verify.CheckStatusFailed {
			t.Errorf("%s with a finding: devmap_diff_check = %+v", fields, c)
		}
	}
}

// A breaking-check that found a break failed, even when it could not read
// everything, and one that found none and could not did not run.
func TestABreakingCheckThatStoppedEarlyKeepsItsResult(t *testing.T) {
	in := minimalCleanEvalInput()
	in.Breaking = &devmap.BreakingCheckReport{Verdict: "blocking", BlockingCount: 1, BaseSHA: testBase, HeadSHA: testHead,
		Findings: []devmap.BreakingFinding{{Kind: "removed_symbol", Severity: "error", FilePath: "pkg/a.go", SymbolName: "helper", Blocking: true}},
		Degraded: []devmap.BreakingDegradedReason{{Code: "git_diff_failed"}}}
	rep := Evaluate(in)
	if c := checkStatus(t, rep, "breaking_check"); c.Status != verify.CheckStatusFailed || rep.ExitCode != ExitFail || len(rep.Findings) != 1 || len(rep.Degraded) != 1 {
		t.Errorf("with a finding: %+v exit=%d %+v %+v", c, rep.ExitCode, rep.Findings, rep.Degraded)
	}
	in.Breaking.Verdict, in.Breaking.BlockingCount, in.Breaking.Findings = "degraded", 0, nil
	rep = Evaluate(in)
	if c := checkStatus(t, rep, "breaking_check"); c.Status != verify.CheckStatusNotRun || c.Reason != "git_diff_failed" || rep.ExitCode != ExitError {
		t.Errorf("without one: %+v exit=%d", c, rep.ExitCode)
	}
	// A finding that breaks nothing does not hide why the check stopped.
	in.Breaking.Findings = []devmap.BreakingFinding{{Kind: "route_high_risk_impact", Severity: "advisory"}}
	if c := checkStatus(t, Evaluate(in), "breaking_check"); c.Status != verify.CheckStatusNotRun || c.Reason != "git_diff_failed" {
		t.Errorf("with an advisory finding only: %+v", c)
	}
	in.Breaking.Verdict, in.Breaking.Degraded = "pass", nil
	if c := checkStatus(t, Evaluate(in), "breaking_check"); c.Status != verify.CheckStatusFailed {
		t.Errorf("with an advisory finding and nothing degraded: %+v", c)
	}
}

// A preview of a base that was cut has an error and a report, and both count.
func TestPreviewOfACutBaseKeepsWhatItFound(t *testing.T) {
	in := minimalCleanEvalInput()
	in.Previews = previewOf(devmap.PreviewSymbol{QualifiedName: "pkg/a.go::gone", Change: devmap.PreviewChangeRemoved})
	in.Previews[0].Err = errors.New("cut")
	rep := Evaluate(in)
	if rep.ExitCode != ExitFail || len(rep.Findings) != 1 || len(rep.Degraded) != 1 || rep.Degraded[0].Code != "preview_unavailable" {
		t.Fatalf("exit=%d %+v %+v", rep.ExitCode, rep.Findings, rep.Degraded)
	}
	if c := checkStatus(t, rep, "devmap_preview"); c.Status != verify.CheckStatusFailed {
		t.Errorf("devmap_preview = %+v", c)
	}
	in.Previews[0].Report.Symbols = nil
	if c := checkStatus(t, Evaluate(in), "devmap_preview"); c.Status != verify.CheckStatusNotRun || c.Reason != "preview_unavailable" {
		t.Errorf("devmap_preview without a finding = %+v", c)
	}
}

// One file that could not be previewed, or a scan that stopped, does not hide
// the break that was found, and the reason stays in the report.
func TestAPreviewOrShapeCheckThatFoundABreakFailedEvenWhenIncomplete(t *testing.T) {
	gone := devmap.PreviewSymbol{QualifiedName: "pkg/a.go::gone", Change: devmap.PreviewChangeRemoved}
	for code, other := range map[string]PreviewCheckResult{
		"preview_unavailable":   {Path: "pkg/b.go", Err: errors.New("boom")},
		"preview_skipped_files": {Path: "pkg/b.go", Skipped: true},
		"preview_parse_failed":  {Path: "pkg/b.go", Report: &devmap.PreviewReport{FilePath: "pkg/b.go", ParseStatus: "Failed"}},
	} {
		in := minimalCleanEvalInput()
		in.Previews = append(previewOf(gone), other)
		rep := Evaluate(in)
		if c := checkStatus(t, rep, "devmap_preview"); c.Status != verify.CheckStatusFailed || c.Reason != "breaking_change_detected" {
			t.Errorf("%s with a finding: %+v", code, c)
		}
		if rep.ExitCode != ExitFail || len(rep.Findings) != 1 || len(rep.Degraded) != 1 || rep.Degraded[0].Code != code {
			t.Errorf("%s with a finding: exit=%d %+v %+v", code, rep.ExitCode, rep.Findings, rep.Degraded)
		}
		in.Previews = append(previewOf(), other)
		if c := checkStatus(t, Evaluate(in), "devmap_preview"); c.Status != verify.CheckStatusNotRun || c.Reason != code {
			t.Errorf("%s without a finding: %+v", code, c)
		}
	}

	in := minimalCleanEvalInput()
	in.ShapeCheck = &devmap.ShapeCheckReport{Mismatches: []devmap.ShapeCheckItem{{Verb: "GET", Route: "/api/me", Mismatch: true}}}
	rep := Evaluate(in)
	if c := checkStatus(t, rep, "devmap_shape_check"); c.Status != verify.CheckStatusFailed || c.Reason != "api_shape_mismatch" {
		t.Errorf("shape check with a finding: %+v", c)
	}
	if rep.ExitCode != ExitFail || len(rep.Findings) != 1 || len(rep.Degraded) != 1 || rep.Degraded[0].Code != "shape_check_incomplete" {
		t.Errorf("shape check with a finding: exit=%d %+v %+v", rep.ExitCode, rep.Findings, rep.Degraded)
	}
	in.ShapeCheck.Mismatches = nil
	if c := checkStatus(t, Evaluate(in), "devmap_shape_check"); c.Status != verify.CheckStatusNotRun || c.Reason != "shape_check_incomplete" {
		t.Errorf("shape check without a finding: %+v", c)
	}
}

func TestMergeResultsWithholdSecretPathsAndNameSiblings(t *testing.T) {
	const secret = "deploy/.env.production"
	in := minimalCleanEvalInput()
	in.MergeTree = &MergeTreeSummary{SiblingsChecked: 1, ConflictCount: 1, Results: []MergeTreeSiblingResult{
		{Ref: "origin/feature-x", HasConflict: true, ConflictPaths: []string{secret, "a.go"}},
	}}
	in.MergeQueuePlan = &devmap.MergeQueuePlanReport{
		Status: "conflicts", Verified: true,
		ConflictMatrix: []devmap.MergeQueueConflictEdge{{
			TargetA: testHead, TargetB: "feature-x", Relation: "git_merge_tree", GitMergeTreeConflict: true,
			DirectSymbols:       []devmap.MergeQueueSymbolRef{{FilePath: secret, QualifiedName: secret + "::TOKEN"}, {FilePath: "a.go", QualifiedName: "a.go::F"}},
			AddedPathCollisions: []string{secret},
			CallerCalleeEdges:   []devmap.MergeQueueSymbolLink{{CallerFile: secret, CallerSymbol: secret + "::C", CalleeFile: secret, CalleeSymbol: secret + "::D"}},
			MergeTreePaths:      []string{secret},
		}},
		Targets:       []devmap.MergeQueueTargetRisk{{Target: "feature-x", ConflictsWithBase: true, BaseConflictPaths: []string{secret, "b.go"}}},
		BaseConflicts: []devmap.MergeQueueBaseConflict{{Target: "feature-x", Paths: []string{secret, "b.go"}}},
		// The planner names files in these texts too.
		DegradedReason: "'feature-x': 2 changed symbol(s) are not in the index of the base commit, in " + secret + ", c.go",
		DiagnosticNote: "1 changed file(s) are left out of the index and were not compared by symbol: " + secret,
	}
	in.MergeQueueLabels = map[string]string{testHead: "topic/a-1"}
	// The blast names the same file as one it could not attribute.
	in.Blast.Complete = false
	in.Blast.Unattributed = []devmap.BlastUnattributed{{Path: secret, Reason: "file_not_indexed"}, {Path: secret, Reason: "outside_every_symbol"}}
	in.Blast.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}
	before, _ := json.Marshal([]any{in.MergeTree, in.MergeQueuePlan, in.Blast})
	rep := Evaluate(in)
	if len(rep.Blast.Degraded) != 1 || len(rep.Blast.Notices) != 1 {
		t.Fatalf("the blast must name the file in a gap and in a notice: %+v", rep.Blast)
	}
	raw, err := json.Marshal(rep)
	if err != nil {
		t.Fatal(err)
	}
	md := RenderMarkdown(rep)
	for name, out := range map[string]string{"json": string(raw), "markdown": md} {
		if strings.Contains(out, secret) {
			t.Errorf("%s names the secret path:\n%s", name, out)
		}
		if !strings.Contains(out, policy.WithheldSecretPath) {
			t.Errorf("%s does not say a path was withheld", name)
		}
	}
	if !strings.Contains(string(raw), "a.go::F") {
		t.Error("an ordinary symbol was withheld too")
	}
	if want := "in the index of the base commit, in " + policy.WithheldSecretPath + ", c.go"; !strings.Contains(string(raw), want) {
		t.Errorf("the report does not say %q:\n%s", want, raw)
	}
	for _, ref := range []string{"`origin/feature-x`", "`topic/a-1` <-> `feature-x`", "| `feature-x` | `" + policy.WithheldSecretPath + "`, `b.go` |"} {
		if !strings.Contains(md, ref) {
			t.Errorf("markdown does not name %s:\n%s", ref, md)
		}
	}
	if after, _ := json.Marshal([]any{in.MergeTree, in.MergeQueuePlan, in.Blast}); string(after) != string(before) {
		t.Error("Evaluate changed its input")
	}

	in.MergeTree = &MergeTreeSummary{SiblingsChecked: 1, Results: []MergeTreeSiblingResult{{Ref: "x`|<b>", Error: "boom"}}}
	if md := RenderMarkdown(Evaluate(in)); strings.Contains(md, "<b>") || !strings.Contains(md, "| `unknown` | error |") {
		t.Errorf("a ref that is no ref token must not render:\n%s", md)
	}
}

// secretPathsToSplit are credential paths with the characters that separate the
// paths of a message.
var secretPathsToSplit = []string{
	"secrets/acme prod.go",
	"secrets/acme, prod.go",
	"secrets/acme; prod.go",
	`secrets/acme "prod" key.go`,
	"secrets/acme's prod.go",
	"secrets/acme`prod`.go",
	`secrets/acme\prod key.go`,
	"our deploy, prod.pem",
}

// The planner writes a path as a JSON string where it names one in a text.
func TestMergeQueuePlanWithholdsAWholeSecretPath(t *testing.T) {
	for _, secret := range secretPathsToSplit {
		quoted, err := json.Marshal(secret)
		if err != nil {
			t.Fatal(err)
		}
		text := "'feature-x': 2 changed symbol(s) are not in the index of the base commit, in \"a b.go\", " + string(quoted) + ", \"c.go\"; 'y': z"
		in := &devmap.MergeQueuePlanReport{DegradedReason: text, DiagnosticNote: text}
		out := RedactMergeQueuePlan(in)
		want := "'feature-x': 2 changed symbol(s) are not in the index of the base commit, in \"a b.go\", \"" + policy.WithheldSecretPath + "\", \"c.go\"; 'y': z"
		if out.DegradedReason != want || out.DiagnosticNote != want {
			t.Errorf("%s:\n got %s\n and %s\nwant %s", secret, out.DegradedReason, out.DiagnosticNote, want)
		}
		if in.DegradedReason != text {
			t.Error("the caller's plan was changed")
		}
	}
}

// In doubt about where a path starts or ends, more is withheld than needed.
func TestSecretPathsInFreeTextAreWithheldInDoubt(t *testing.T) {
	for _, text := range []string{
		`can't read "secrets/acme's prod key.go"`,
		"can't read secrets/acme's prod key.go",
		"can't read 'secrets/acme's prod key.go'",
		"can't read `secrets/acme's prod key.go` now",
		`say " and read "secrets/acme, prod key.go"`,
		"a.go:secrets/acme prod key.go",
		"(secrets/acme prod key.go)",
		"[secrets/acme (prod) key.go]",
		"path=secrets/acme prod key.go",
		"path='secrets/acme' prod key.go'",
		"read <secrets/acme;prod,key.go>: denied",
		"error: |secrets/acme prod key.go",
		"x secrets/acme prod key.go and deploy/.env prod",
		`can't "a b.go", "secrets/acme's, prod key.go" or can't`,
	} {
		got := redactPathsInText(text)
		if !strings.Contains(got, policy.WithheldSecretPath) {
			t.Errorf("redactPathsInText(%q) = %q does not say that a path was withheld", text, got)
		}
		for _, part := range []string{"acme", "prod", "key", "s prod"} {
			if strings.Contains(got, part) {
				t.Errorf("redactPathsInText(%q) = %q names %q", text, got, part)
			}
		}
	}
	for text, want := range map[string]string{
		"(secrets/a b.go): denied": "(secret_path): denied",
		"path=secrets/a b.go":      "path=secret_path",
		"a.go:secrets/x y.go":      "a.go:secret_path",
	} {
		if got := redactPathsInText(text); got != want {
			t.Errorf("redactPathsInText(%q) = %q, want %q", text, got, want)
		}
	}
}

// A message is as long as what a pull request can name, so what it costs to read
// it must not grow faster than its length.
func TestRedactingALongTextIsBounded(t *testing.T) {
	const secret = "deploy/.env.production"
	// Words that are short enough to be judged, with 2,000 starts each.
	word := strings.Repeat("=a", 2000) + " "
	start := time.Now()
	redactPathsInText(strings.Repeat(word, 4))
	if took := time.Since(start); took > 5*time.Second {
		t.Errorf("4 words of %d bytes took %v", len(word), took)
	}
	for name, text := range map[string]string{
		"starts":   strings.Repeat("=a", 1<<20),
		"names":    strings.Repeat("a.go, ", 1<<17),
		"secrets":  strings.Repeat(secret+", ", 1<<16),
		"quoted":   strings.Repeat(`"`+secret+`", `, 1<<16),
		"one path": strings.Repeat("a", 1<<20),
		"quotes":   strings.Repeat(`"'`, 1<<19),
		"brackets": strings.Repeat("(secrets/a", 1<<17),
	} {
		start := time.Now()
		got := redactPathsInText(text)
		if took := time.Since(start); took > 5*time.Second {
			t.Errorf("%s: %d bytes took %v", name, len(text), took)
		}
		if strings.Contains(got, ".env") || strings.Contains(got, "secrets/") {
			t.Errorf("%s: a secret path is left", name)
		}
		if !strings.HasSuffix(got, policy.WithheldSecretPath) {
			t.Errorf("%s: the text that was not looked at is not withheld", name)
		}
	}

	// The cut can fall inside a path, and what is left of it must not show.
	for cut := range len(secret) + 4 {
		for _, quote := range []string{"", `"`} {
			filler := strings.Repeat(strings.Repeat("x", 63)+" ", maxRedactedText/64)[:maxRedactedText-cut]
			got := redactPathsInText(filler + " " + quote + "my-private.key" + quote + strings.Repeat(" tail", 100))
			if strings.Contains(got, "my") || strings.Contains(got, ".key") {
				t.Errorf("cut %d, quote %q: %q is left", cut, quote, got[len(filler)-4:])
			}
		}
	}
	if got := redactPathsInText("x=1 a=b:c?d=e " + secret + " z"); !strings.HasPrefix(got, "x=1 a=b:c?d=e secret_path") {
		t.Errorf("an ordinary text was changed: %q", got)
	}
}

// Text the planner did not write, such as git's, names a path in any form.
func TestSecretPathsInFreeTextLeaveNoPart(t *testing.T) {
	for text, want := range map[string]string{
		"in secrets/acme prod.go":                          "in secret_path",
		"in secrets/acme prod.go, c.go":                    "in secret_path, c.go",
		"in deploy/.env.production, c.go":                  "in secret_path, c.go",
		"error: secrets/acme prod.go: denied":              "error: secret_path: denied",
		"error: deploy/.env: denied":                       "error: secret_path: denied",
		"pathspec 'secrets/acme prod.go' did not match":    "pathspec 'secret_path' did not match",
		`the worktree's file "secrets/a b.go" isn't there`: `the worktree's file "secret_path" isn't there`,
		"git exceeded 10s and was killed":                  "git exceeded 10s and was killed",
		`"" '' "src/env file.go", "docs/secrets of it.md"`: `"" '' "src/env file.go", "docs/secrets of it.md"`,
		"": "",
	} {
		if got := redactPathsInText(text); got != want {
			t.Errorf("redactPathsInText(%q) = %q, want %q", text, got, want)
		}
	}
}
