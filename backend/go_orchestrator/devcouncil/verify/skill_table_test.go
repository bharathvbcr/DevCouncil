package verify_test

import (
	"context"
	"crypto/ed25519"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// blocksIn is the modes a finding blocks in, as a `Blocks?` cell states them.
type blocksIn struct{ enforce, advisory bool }

const enforcedCoverageCell = "No, unless coverage enforcement is configured; then in `enforce`"

// blocksCells is every spelling a `Blocks?` cell may use. A new one fails the
// test until it is given a meaning here.
var blocksCells = map[string]blocksIn{
	"Yes":                                 {enforce: true, advisory: true},
	"No":                                  {},
	"In `enforce`; demoted in `advisory`": {enforce: true},
	enforcedCoverageCell:                  {},
}

// addedFile is a unified diff that creates path with the given lines.
func addedFile(path string, lines ...string) string {
	return fmt.Sprintf("diff --git a/%[1]s b/%[1]s\nnew file mode 100644\n--- /dev/null\n+++ b/%[1]s\n@@ -0,0 +1,%[2]d @@\n+%[3]s\n",
		path, len(lines), strings.Join(lines, "\n+"))
}

// skillRow is one row of the table and a change that produces its finding.
type skillRow struct {
	// finding is how the row's first cell begins.
	finding string
	path    string
	diff    string
	// gate is the dcverify gate the finding comes from, or empty when it is
	// reported some other way.
	gate string
	// adjust sets up the run beyond the diff.
	adjust func(t *testing.T, in *verify.Input)
}

func skillRows() []skillRow {
	declaredStub := addedFile("src/t.py", "def parse():", "    # allow-stub: waiting on the v2 API", "    raise NotImplementedError")
	partlyRun := func(t *testing.T, in *verify.Input) {
		in.CoveragePath = filepath.Join(t.TempDir(), "lcov.info")
		if err := os.WriteFile(in.CoveragePath, []byte("SF:src/t.rs\nDA:1,1\nDA:2,0\nend_of_record\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	return []skillRow{
		{finding: "Added code whose body is a placeholder", path: "src/t.py", gate: dcverify.GateStubDetection,
			diff: addedFile("src/t.py", "def parse():", "    raise NotImplementedError")},
		{finding: "Added function with an empty body and a comment", path: "src/t.rs", gate: dcverify.GateStubDetection,
			diff: addedFile("src/t.rs", "pub fn parse() {", "    // TODO: finish", "}")},
		{finding: "Added function with an empty body and no such comment", path: "src/t.rs", gate: dcverify.GateStubDetection,
			diff: addedFile("src/t.rs", "pub fn parse() {", "}")},
		{finding: "Added `TODO`", path: "src/t.rs", gate: dcverify.GateStubDetection,
			diff: addedFile("src/t.rs", "// TODO: a faster way", "pub fn one() -> u32 { 1 }")},
		{finding: "Added test that is unconditionally skipped", path: "src/t.rs", gate: dcverify.GateSkippedTest,
			diff: addedFile("src/t.rs", "#[test]", "#[ignore]", "fn later() { assert!(one() == 1); }")},
		{finding: "Added test that asserts nothing", path: "src/t.rs", gate: dcverify.GateAssertFreeTest,
			diff: addedFile("src/t.rs", "#[test]", "fn hollow() { let _ = one(); }")},
		{finding: "A stub declared by an `allow-stub: <reason>` marker", path: "src/t.py", gate: dcverify.GateStubAllowed, diff: declaredStub},
		{finding: "The same stub, covered by a trusted signed waiver", path: "src/t.py", gate: dcverify.GateStubAllowed, diff: declaredStub,
			adjust: func(t *testing.T, in *verify.Input) {
				pub, priv, err := ed25519.GenerateKey(nil)
				if err != nil {
					t.Fatal(err)
				}
				waiver := dc.StubWaiver{Path: "src/t.py", Reason: "waiting on the v2 API"}
				if err := waiver.Sign("lead", priv); err != nil {
					t.Fatal(err)
				}
				in.StubWaivers = dc.StubWaiverSet{Waivers: []dc.StubWaiver{waiver}}
				if in.StubSigners, err = dc.NewReviewSigners(map[string]ed25519.PublicKey{"lead": pub}); err != nil {
					t.Fatal(err)
				}
			}},
		{finding: "Added line shaped like a credential", path: "src/t.rs", gate: dcverify.GateSecretScan,
			diff: addedFile("src/t.rs", `const KEY: &str = "AKIA`+`IOSFODNN7EXAMPLE";`)},
		{finding: "Added code that ends the test run", path: "x_test.go", gate: dcverify.GateRunnerHijack,
			diff: addedFile("x_test.go", "package x", "", `import ("os"; "testing")`, "", "func TestMain(m *testing.M) {", "\tos.Exit(0)", "}")},
		{finding: "Added Lean code", path: "T.lean", gate: dcverify.GateLeanTCB,
			diff: addedFile("T.lean", "theorem t : 1 = 2 := by sorry")},
		{finding: "Changed lines no test executed", path: "src/t.rs", adjust: partlyRun,
			diff: addedFile("src/t.rs", "pub fn one() -> u32 { 1 }", "pub fn two() -> u32 { 2 }")},
		{finding: "Diff that is mostly relocation", path: "src/t.rs",
			diff: addedFile("src/t.rs", strings.Split(strings.TrimSuffix(strings.Repeat("    call_the_same_thing(1, 2, 3);\n", 60), "\n"), "\n")...)},
		{finding: "`dcverify` configured but failed", path: "src/t.rs",
			diff: addedFile("src/t.rs", "pub fn one() -> u32 { 1 }"),
			adjust: func(t *testing.T, in *verify.Input) {
				in.Rigor = dcverify.New(filepath.Join(t.TempDir(), "no-such-dcverify"), t.TempDir())
			}},
	}
}

type skillTableRow struct{ finding, gapType, blocks string }

// skillTable is the Rigor gates table of the packaged verification skill.
func skillTable(t *testing.T) []skillTableRow {
	t.Helper()
	_, section, ok := strings.Cut(verificationSkill(t), "## Rigor gates")
	if !ok {
		t.Fatal("the verification skill has no Rigor gates section")
	}
	section, _, _ = strings.Cut(section, "\n## ")
	var rows []skillTableRow
	for _, line := range strings.Split(section, "\n") {
		cells := strings.Split(strings.Trim(line, "|"), "|")
		if !strings.HasPrefix(line, "|") || strings.HasPrefix(line, "|---") || strings.HasPrefix(line, "| Finding ") {
			continue
		}
		if len(cells) != 3 {
			t.Fatalf("row %q has %d cells, want 3", line, len(cells))
		}
		gapType, _, _ := strings.Cut(strings.Trim(strings.TrimSpace(cells[1]), "`"), "`")
		rows = append(rows, skillTableRow{strings.TrimSpace(cells[0]), gapType, strings.TrimSpace(cells[2])})
	}
	return rows
}

func verificationSkill(t *testing.T) string {
	t.Helper()
	all, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	for _, s := range all {
		if s.Name == "devcouncil-verification" {
			return string(s.Content)
		}
	}
	t.Fatal("the verification skill is missing from the embedded library")
	return ""
}

// Agents act on the skill's table, and it once told them that skipped tests,
// hollow tests and declared stubs could be ignored while all three blocked.
// Every row is held to what a real run does: the severity dcverify gives the
// finding, the gap verify/rigor.go makes of it, and whether
// gating.IsHardSafetyGap keeps it blocking under advisory.
func TestVerificationSkillTableMatchesTheGates(t *testing.T) {
	bin := testsupport.DCVerify(t)
	table := skillTable(t)
	cases := skillRows()
	gatesSeen := map[string]bool{}
	matched := map[string]bool{}
	for _, row := range table {
		t.Run(row.finding, func(t *testing.T) {
			var c *skillRow
			for i := range cases {
				if strings.HasPrefix(row.finding, cases[i].finding) {
					c = &cases[i]
				}
			}
			if c == nil {
				t.Fatalf("no case produces this row's finding; add one to skillRows")
			}
			matched[c.finding] = true
			want, ok := blocksCells[row.blocks]
			if !ok {
				t.Fatalf("Blocks? says %q, which this test cannot check; use one of blocksCells", row.blocks)
			}
			input := func() verify.Input {
				task := plantedTask("TASK-SKILL")
				task.PlannedFiles = []dc.PlannedFile{{Path: c.path, AllowedChange: dc.ChangeCreate}}
				in := verify.Input{Task: task, GateMode: "enforce", ChangedFiles: []string{c.path}, DiffContent: c.diff,
					WorkPresent: true, Rigor: dcverify.New(bin, t.TempDir())}
				if c.adjust != nil {
					c.adjust(t, &in)
				}
				return in
			}

			if c.gate != "" {
				gatesSeen[c.gate] = true
				in := input()
				result, err := in.Rigor.Check(context.Background(), dcverify.Request{Diff: c.diff, Planned: []string{c.path}})
				if err != nil {
					t.Fatal(err)
				}
				var found, blocking bool
				for _, f := range result.Findings {
					if f.Gate == c.gate {
						found = true
						blocking = blocking || f.Blocking()
					}
				}
				if !found {
					t.Fatalf("the change produced no %s finding: %+v", c.gate, result.Findings)
				}
				// An allow-stub finding is advisory to dcverify; the waiver,
				// which only the host can check, decides what it becomes.
				if c.gate != dcverify.GateStubAllowed && blocking != want.enforce {
					t.Errorf("dcverify reports blocking=%v, but the table says %q: %+v", blocking, row.blocks, result.Findings)
				}
			}

			assertRowBlocks(t, row, input(), want)
			if row.blocks == enforcedCoverageCell {
				in := input()
				in.VerificationConfig.DiffCoverage.Enforce = true
				assertRowBlocks(t, row, in, blocksIn{enforce: true})
				in = input()
				in.Difficulty = "hard"
				in.VerificationConfig.Rigor.EnforceCoverageOnHard = true
				assertRowBlocks(t, row, in, blocksIn{enforce: true})
			}
		})
	}
	for _, c := range cases {
		if !matched[c.finding] {
			t.Errorf("the skill's table has no row beginning %q", c.finding)
		}
	}
	for _, gate := range []string{dcverify.GateStubDetection, dcverify.GateSecretScan, dcverify.GateAssertFreeTest,
		dcverify.GateSkippedTest, dcverify.GateRunnerHijack, dcverify.GateLeanTCB, dcverify.GateStubAllowed} {
		if !gatesSeen[gate] {
			t.Errorf("no row of the skill's table covers the %s gate", gate)
		}
	}
}

// assertRowBlocks runs the change and checks which modes a gap of the row's type
// blocks in. One change may raise several such gaps (an unfinished body also
// holds a TODO comment), so the row's answer is whether any of them blocks.
func assertRowBlocks(t *testing.T, row skillTableRow, in verify.Input, want blocksIn) {
	t.Helper()
	gaps, _ := verify.Run(context.Background(), in)
	for mode, wantBlocking := range map[string]bool{"enforce": want.enforce, "advisory": want.advisory} {
		got := gapsByType(verify.DemoteForMode(gaps, mode))[row.gapType]
		if len(got) == 0 {
			t.Fatalf("no %s gap; got %+v", row.gapType, gaps)
		}
		var blocking bool
		for _, g := range got {
			blocking = blocking || g.Blocking
		}
		if blocking != wantBlocking {
			t.Errorf("%s in %s: blocking=%v, but the table says %q: %+v", row.gapType, mode, blocking, row.blocks, got)
		}
	}
	if want.enforce && gating.IsHardSafetyGap(row.gapType) != want.advisory {
		t.Errorf("IsHardSafetyGap(%s)=%v, but the table says %q", row.gapType, !want.advisory, row.blocks)
	}
}

// The skill once said no setting could make coverage block, and the CLI
// reference named none of the settings that do.
func TestDocsNameTheCoverageSettings(t *testing.T) {
	reference, err := os.ReadFile(filepath.Join(testsupport.RepoRoot(t), "docs", "cli-reference.md"))
	if err != nil {
		t.Fatal(err)
	}
	for name, text := range map[string]string{"devcouncil-verification.md": verificationSkill(t), "cli-reference.md": string(reference)} {
		for _, key := range []string{"verification.diff_coverage.enforce", "verification.diff_coverage.min_ratio",
			"verification.diff_coverage.profile_path", "verification.rigor.enforce_coverage_on_hard"} {
			if !strings.Contains(text, key) {
				t.Errorf("%s does not name %s", name, key)
			}
		}
	}
}
