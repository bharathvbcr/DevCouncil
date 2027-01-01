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
		DegradedReason:    "'feature-x': 2 changed symbol(s) are not in the index of the base commit, in \"" + secret + "\", \"c.go\"",
		DiagnosticNote:    "pathspec '" + secret + "' did not match",
		UnverifiedTargets: []devmap.MergeQueueUnverifiedTarget{{Target: "feature-x"}},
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
	plan := rep.MergeQueuePlan
	if want := "in the index of the base commit, in \"" + policy.WithheldSecretPath + "\", \"c.go\""; !strings.HasSuffix(plan.DegradedReason, want) {
		t.Errorf("the reason is %q and does not end in %q", plan.DegradedReason, want)
	}
	// What is not known about a text costs its cause, not the target.
	if plan.DiagnosticNote != withheldText || len(plan.UnverifiedTargets) != 1 {
		t.Errorf("note %q, unverified targets %v", plan.DiagnosticNote, plan.UnverifiedTargets)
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

// Nothing says where a path that the planner did not list starts or ends, so the
// whole text goes.
func TestATextThatNamesASecretPathIsWithheldAsAWhole(t *testing.T) {
	texts := []string{
		"can't read secrets/acme's prod key.go",
		"can't read 'secrets/acme's prod key.go'",
		"can't read `secrets/acme's prod key.go` now",
		"a.go:secrets/acme prod key.go",
		"[secrets/acme (prod) key.go]",
		"path=secrets/acme prod key.go",
		"read <secrets/acme;prod,key.go>: denied",
		"error: |secrets/acme prod key.go",
		"in secrets/acme, prod.go",
		"in our deploy, prod.pem",
		"in packages/@acme+x%20y~/prod.key",
		"in secrets/@acme/prod.go",
		"in secrets/(prod).go",
		"in 本番secrets/acme.go",
		"error: deploy/.env: denied",
		"in secrets:/x.go",
		"in deploy/Secrets:/x.go: denied",
		"in a:credentials:b c/x.go",
		"in secrets::$INDEX_ALLOCATION\\x.go",
		`in secrets:"a b"/x.go`,
		"see id_rsa.",
		// The quotes are part of the name, or of a sentence that holds it.
		`pathspec 'secrets/acme "prod" key.go' did not match`,
		`pathspec 'secrets/"prod" key.go' did not match`,
		`error: "cannot read secrets/acme.go"`,
		`error: "cannot read secrets/acme.go now", "b.go"`,
		`error: our "b/secrets/c" prod.go`,
		`error: our"b/secrets/c", prod.go`,
		`the file "secrets/a b.go" isn't there`,
		`secrets/acme: also in "docs/a.md", "b.go"`,
		// A name can hold a line break, on either side of what is secret in it.
		"cannot read secrets/acme\nprod.go",
		"cannot read our deploy\nprod.pem",
		"cannot read secrets/acme\r\nprod.go",
		// The quotes do not pair up.
		`say " and read "docs/acme, prod key.go"`,
		"in \"docs/acme\nprod.go\"",
		`in "docs/acme \q prod.go"`,
		`in "docs/acme`,
	}
	for _, text := range texts {
		if got := redactPathsInText(text); got != withheldText {
			t.Errorf("redactPathsInText(%q) = %q", text, got)
		}
	}
	for _, text := range []string{
		"",
		"git exceeded 10s and was killed",
		"no secrets: none, error: docs",
		"error: cannot read docs/a.md: denied",
		"git diff failed: fatal: bad revision 'a...b' (exit status: 128)",
		"x=1 a=b:c?d=e https://example.com/a?b=c&d=e",
		"native git merge-tree timed out: wall-clock budget exhausted before merge-tree check",
		`git did not say whether the base moved or deleted "a b.go", "c.go" and 3 more: no time was left to ask git`,
		`"" '' "src/env file.go", "docs/of it.md"`,
	} {
		if got := redactPathsInText(text); got != text {
			t.Errorf("redactPathsInText(%q) = %q", text, got)
		}
	}
	// A name the planner listed is one JSON string, whatever it holds.
	got := redactPathsInText(`'x': in "secrets/a\nb.go", "c.go", "d.pem" and 2 more; 'y': moved or deleted "a\"b/.env": late`)
	if want := `'x': in "secret_path", "c.go", "secret_path" and 2 more; 'y': moved or deleted "secret_path": late`; got != want {
		t.Errorf("got  %s\nwant %s", got, want)
	}
}

// A message is as long as what a pull request can name, so what it costs to read
// it must not grow faster than its length. The price of a byte is compared
// between one length and the next: a time limit alone measures the machine, and
// the race detector on a busy runner took six seconds for work that is linear.
// Three lengths, because a spelling that is very long is given up at once, which
// makes work that is quadratic up to there look cheap in the longest text.
func TestRedactingALongTextIsBounded(t *testing.T) {
	const (
		// From one length to the next. Work that grows with the square of the
		// length costs as many times as much per byte in the longer text.
		step      = 8
		maxGrowth = 3
		// Below this a time is mostly noise.
		measurable = 50 * time.Millisecond
		// What no slow machine excuses.
		ceiling = 30 * time.Second
	)
	for name, text := range map[string]func(n int) string{
		"starts":   func(n int) string { return strings.Repeat("=a", n/2) },
		"names":    func(n int) string { return strings.Repeat("a.go, ", n/6) },
		"listed":   func(n int) string { return strings.Repeat(`, "secrets/a"`, n/13) },
		"one word": func(n int) string { return strings.Repeat("a", n) },
		"dots":     func(n int) string { return strings.Repeat("a.", n/2) },
		"quotes":   func(n int) string { return strings.Repeat(`"'`, n/2) },
		"slashes":  func(n int) string { return strings.Repeat("a/ ", n/3) },
		"colons":   func(n int) string { return strings.Repeat("a:", n/2-1) + "/x" },
	} {
		// What one reading of in takes, out of as many as asked.
		cost := func(in string, times int) time.Duration {
			start := time.Now()
			for range times {
				if strings.Contains(redactPathsInText(in), "secrets/") {
					t.Fatalf("%s: a secret path is left", name)
				}
			}
			return time.Since(start) / time.Duration(times)
		}
		for longer := maxRedactedText / step; longer <= maxRedactedText; longer *= step {
			short, long := text(longer/step), text(longer)
			// The least of some attempts, because other work on the machine only
			// adds. It interrupts a long run more often than a short one, so both
			// read as many bytes.
			tookShort, tookLong := ceiling, ceiling
			var growth float64
			for range 6 {
				tookShort = min(tookShort, cost(short, step))
				tookLong = min(tookLong, cost(long, 1))
				growth = float64(tookLong) / float64(len(long)) * float64(len(short)) / float64(tookShort)
				if tookLong >= ceiling || tookLong <= measurable || growth <= maxGrowth {
					break
				}
			}
			if tookLong >= ceiling || tookLong > measurable && growth > maxGrowth {
				t.Errorf("%s: %d bytes took %v, %.1f times as much per byte as %d bytes", name, len(long), tookLong, growth, len(short))
			}
		}
	}
	if got := redactPathsInText(strings.Repeat("a ", maxRedactedText)); got != withheldText {
		t.Errorf("a text that is too long was read: %d bytes", len(got))
	}
}
