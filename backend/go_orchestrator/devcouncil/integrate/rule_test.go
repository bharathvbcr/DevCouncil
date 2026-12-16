package integrate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The rule must not tell an agent it is gated when nothing gates it. Hooks are
// retired and both gate switches default off, so a mandate here only produces
// agents that stop to ask for a lease before running a command.
func TestCursorRuleDoesNotMandateTheTaskLoop(t *testing.T) {
	for _, phrase := range []string{
		"do not guess task state",
		"Use DevCouncil MCP tools for status, checkout, scope, and verify",
	} {
		if strings.Contains(legacyCursorRule, phrase) {
			t.Fatalf("the legacy rule still mandates the task loop: %q", phrase)
		}
	}
	for _, phrase := range []string{
		"no task lease",
		"opt-in",
		"components and modules",
		"Manvi",
	} {
		if !strings.Contains(legacyCursorRule, phrase) {
			t.Fatalf("the legacy rule no longer says the task loop is optional: %q missing", phrase)
		}
	}
}

// Navigation stays directive. Softening the task loop must not soften this:
// an agent that guesses where a symbol lives answers from the wrong file.
func TestCursorRuleKeepsDevmapDirective(t *testing.T) {
	for _, phrase := range []string{
		"Navigate with DevMap before reading or grepping",
		"devmap_explore",
		"devmap_impact",
		"devmap_affected_tests",
		"impact analysis before editing",
		"truncated",
		"gaps.jsonl",
	} {
		if !strings.Contains(legacyCursorRule, phrase) {
			t.Fatalf("legacy DevMap guidance lost %q", phrase)
		}
	}

	bin := devmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "cursor")
	combined := string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap.mdc"))) + "\n" +
		string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap-workflow.mdc"))) + "\n" +
		string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devcouncil-tasks.mdc")))
	for _, phrase := range []string{
		"Query directly first before Grep, Glob, or Read",
		"devmap_explore",
		"devmap_impact",
		"devmap_affected_tests",
		"truncated",
		"gaps.jsonl",
	} {
		if !strings.Contains(combined, phrase) {
			t.Fatalf("generated Cursor rules lost DevMap directive %q", phrase)
		}
	}
}

// A gap goes through `devmap gap-record`. The rule once told agents to record
// a gap "in .devcouncil/codeintel/sessions/gaps.jsonl", a direct write the
// state directory refuses, so an agent following it was blocked.
func TestCursorRuleRecordsGapsThroughTheCommand(t *testing.T) {
	const gapCmd = "devmap gap-record --tool <tool> --gap-id <id> --reason <why>"
	if !strings.Contains(legacyCursorRule, gapCmd) {
		t.Fatalf("the legacy rule must name the gap-record command:\n%s", legacyCursorRule)
	}
	if strings.Contains(legacyCursorRule, "record a gap in ") {
		t.Fatalf("the legacy rule must not send agents to write the gap ledger by hand:\n%s", legacyCursorRule)
	}

	bin := devmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "cursor")
	workflow := string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap-workflow.mdc")))
	if !strings.Contains(workflow, gapCmd) {
		t.Fatalf("devmap-workflow.mdc must name the gap-record command:\n%s", workflow)
	}
	for _, rel := range []string{
		".cursor/rules/devmap.mdc",
		".cursor/rules/devmap-workflow.mdc",
		".cursor/rules/devcouncil-tasks.mdc",
	} {
		text := string(mustRead(t, filepath.Join(root, filepath.FromSlash(rel))))
		if strings.Contains(text, "record a gap in ") {
			t.Fatalf("%s must not send agents to write the gap ledger by hand:\n%s", rel, text)
		}
	}
}

// The rule points only at commands that exist. `dev map query` was a Python
// verb; the Rust CLI has no `query` subcommand, so naming it sends an agent to
// a command that exits non-zero.
func TestCursorRuleNamesNoRetiredCommand(t *testing.T) {
	retired := []string{
		"dev map query",
		"dev graph query",
		"dev integrate cursor --apply",
		"GitNexus",
	}
	for _, cmd := range retired {
		if strings.Contains(legacyCursorRule, cmd) {
			t.Fatalf("the legacy rule names a retired command or tool: %q", cmd)
		}
	}

	bin := devmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "cursor")
	for _, rel := range []string{
		".cursor/rules/devmap.mdc",
		".cursor/rules/devmap-workflow.mdc",
		".cursor/rules/devcouncil-tasks.mdc",
	} {
		text := string(mustRead(t, filepath.Join(root, filepath.FromSlash(rel))))
		for _, cmd := range retired {
			if strings.Contains(text, cmd) {
				t.Fatalf("%s names a retired command or tool: %q", rel, cmd)
			}
		}
	}
}

func TestCursorRuleIsAValidAlwaysAppliedMdc(t *testing.T) {
	checkFrontmatter := func(name, doc, wantAlwaysApply string) {
		t.Helper()
		if !strings.HasPrefix(doc, "---\n") {
			t.Fatalf("%s: an .mdc rule opens with front matter", name)
		}
		rest := doc[4:]
		end := strings.Index(rest, "\n---\n")
		if end < 0 {
			t.Fatalf("%s: front matter is unterminated, so Cursor reads the whole rule as YAML", name)
		}
		front := rest[:end]
		if !strings.Contains(front, "alwaysApply: "+wantAlwaysApply) {
			t.Fatalf("%s: front matter must set alwaysApply: %s; got %q", name, wantAlwaysApply, front)
		}
		if !strings.Contains(front, "description:") {
			t.Fatalf("%s: front matter must carry a description: %q", name, front)
		}
	}

	checkFrontmatter("legacyCursorRule", legacyCursorRule, "true")

	bin := devmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "cursor")
	checkFrontmatter("devmap.mdc", string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap.mdc"))), "true")
	checkFrontmatter("devmap-workflow.mdc", string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap-workflow.mdc"))), "false")
	checkFrontmatter("devcouncil-tasks.mdc", string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devcouncil-tasks.mdc"))), "false")
}

func TestHostRulesMatchCanonicalTemplateAndCarrySharedGuidance(t *testing.T) {
	// Resolve repository root from backend/go_orchestrator/devcouncil/integrate.
	repoRoot, err := filepath.Abs(filepath.Join("..", "..", "..", ".."))
	if err != nil {
		t.Fatal(err)
	}

	antigravityRuleBytes, err := os.ReadFile(filepath.Join(repoRoot, "agents", "antigravity", "rule.md"))
	if err != nil {
		t.Fatalf("read agents/antigravity/rule.md: %v", err)
	}
	embeddedRuleBytes, err := os.ReadFile(filepath.Join(repoRoot, "backend", "go_orchestrator", "devcouncil", "agents", "library", "rules", "devcouncil.md"))
	if err != nil {
		t.Fatalf("read embedded antigravity rule: %v", err)
	}
	if string(antigravityRuleBytes) != string(embeddedRuleBytes) {
		t.Fatal("agents/antigravity/rule.md and embedded library/rules/devcouncil.md diverged")
	}

	antigravityRule := string(antigravityRuleBytes)
	if !strings.HasPrefix(antigravityRule, "---\n") || !strings.Contains(antigravityRule[:strings.Index(antigravityRule[4:], "\n---\n")+4], "trigger: always_on") {
		t.Fatalf("Antigravity rule must preserve trigger: always_on frontmatter:\n%s", antigravityRule)
	}

	bin := devmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "cursor")
	generatedCursorCombined := string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap.mdc"))) + "\n" +
		string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap-workflow.mdc"))) + "\n" +
		string(mustRead(t, filepath.Join(root, ".cursor", "rules", "devcouncil-tasks.mdc")))

	// Both Cursor (legacy template + generated rule set) and Antigravity must carry gap-record, repo_path, and repository.root guidance.
	for name, rule := range map[string]string{
		"legacyCursorRule":         legacyCursorRule,
		"generatedCursorRuleSet":   generatedCursorCombined,
		"agents/antigravity/rule":  antigravityRule,
		"library/rules/devcouncil": string(embeddedRuleBytes),
	} {
		for _, required := range []string{
			"devmap gap-record --tool <tool> --gap-id <id> --reason <why>",
			"repo_path",
			"repository.root",
		} {
			if !strings.Contains(rule, required) {
				t.Errorf("%s missing required shared guidance %q", name, required)
			}
		}
		if strings.Contains(rule, "record a gap in ") {
			t.Errorf("%s still instructs direct writes to gaps.jsonl", name)
		}
	}

	// Verify shared body paragraphs (between frontmatter and host-specific Engineering skills line) match byte-for-byte.
	sharedBody := func(doc string) string {
		_, rest, ok := strings.Cut(doc, "\n---\n\n")
		if !ok {
			t.Fatalf("missing frontmatter separator in:\n%s", doc)
		}
		body, _, ok := strings.Cut(rest, "\nEngineering skills live under ")
		if !ok {
			t.Fatalf("missing skills note delimiter in:\n%s", doc)
		}
		return body
	}
	if gotCursor, gotAg := sharedBody(legacyCursorRule), sharedBody(antigravityRule); gotCursor != gotAg {
		t.Fatalf("Cursor and Antigravity shared rule bodies diverged.\n--- cursor ---\n%s\n--- antigravity ---\n%s", gotCursor, gotAg)
	}
}

func TestCursorIntegrationRetiresOwnedDevCouncilRuleAndLeavesNoAlwaysApplyCopy(t *testing.T) {
	bin := devmapForTest(t)
	root := newRepo(t)
	legacyPath := filepath.Join(root, ".cursor", "rules", "devcouncil.mdc")
	mustMkdirAll(t, filepath.Dir(legacyPath))
	if err := os.WriteFile(legacyPath, []byte(legacyCursorRule), 0o644); err != nil {
		t.Fatal(err)
	}

	first := apply(t, bin, root, "cursor")

	if _, err := os.Stat(legacyPath); !os.IsNotExist(err) {
		t.Fatalf("expected owned .cursor/rules/devcouncil.mdc to be retired, stat err=%v", err)
	}
	if first.Files[cursorRuleRel] != "removed" {
		t.Fatalf("expected receipt to record retirement of %s, got %q", cursorRuleRel, first.Files[cursorRuleRel])
	}

	devmapRule := mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap.mdc"))
	if len(devmapRule) >= 2000 {
		t.Fatalf("expected compact devmap.mdc < 2000 bytes, got %d bytes", len(devmapRule))
	}
	if !strings.Contains(string(devmapRule), "alwaysApply: true") {
		t.Fatalf("expected devmap.mdc to set alwaysApply: true:\n%s", devmapRule)
	}

	workflowRule := mustRead(t, filepath.Join(root, ".cursor", "rules", "devmap-workflow.mdc"))
	if !strings.Contains(string(workflowRule), "alwaysApply: false") {
		t.Fatalf("expected devmap-workflow.mdc to set alwaysApply: false:\n%s", workflowRule)
	}

	tasksRule := mustRead(t, filepath.Join(root, ".cursor", "rules", "devcouncil-tasks.mdc"))
	if !strings.Contains(string(tasksRule), "alwaysApply: false") {
		t.Fatalf("expected devcouncil-tasks.mdc to set alwaysApply: false:\n%s", tasksRule)
	}
	if !strings.Contains(string(tasksRule), "no task lease") {
		t.Fatalf("expected devcouncil-tasks.mdc to keep opt-in task loop guidance:\n%s", tasksRule)
	}

	// Second apply reports unchanged with zero drift.
	second := apply(t, bin, root, "cursor")
	if drifted := second.Drifted(); len(drifted) != 0 {
		t.Fatalf("expected second apply to report zero drift, got %v (files=%v)", drifted, second.Files)
	}
	for path, state := range second.Files {
		if state != "unchanged" {
			t.Fatalf("second apply reported %s as %q, want unchanged", path, state)
		}
	}
}

func TestCursorIntegrationPreservesHandWrittenDevCouncilRule(t *testing.T) {
	bin := devmapForTest(t)
	root := newRepo(t)
	customPath := filepath.Join(root, ".cursor", "rules", "devcouncil.mdc")
	mustMkdirAll(t, filepath.Dir(customPath))
	custom := "---\ndescription: Custom team rule\nalwaysApply: false\n---\n\n# Team notes\n"
	if err := os.WriteFile(customPath, []byte(custom), 0o644); err != nil {
		t.Fatal(err)
	}

	receipt := apply(t, bin, root, "cursor")
	got := mustRead(t, customPath)
	if string(got) != custom {
		t.Fatalf("hand-written .cursor/rules/devcouncil.mdc was modified:\n%s", got)
	}
	if receipt.Files[cursorRuleRel] != "not_ours" {
		t.Fatalf("expected not_ours for hand-written file, got %q", receipt.Files[cursorRuleRel])
	}
}

func TestCursorIntegrationRetainsLegacyRuleWhenDevmapIsOlder(t *testing.T) {
	root := newRepo(t)
	legacyPath := filepath.Join(root, ".cursor", "rules", "devcouncil.mdc")
	mustMkdirAll(t, filepath.Dir(legacyPath))
	if err := os.WriteFile(legacyPath, []byte(legacyCursorRule), 0o644); err != nil {
		t.Fatal(err)
	}

	// Simulate an older devmap binary that succeeds on `integrate cursor`
	// without emitting devmap-workflow.mdc or devcouncil-tasks.mdc.
	stubDir := t.TempDir()
	oldDevmap := filepath.Join(stubDir, "devmap")
	script := "#!/bin/sh\nprintf '{\"host\":\"cursor\",\"check_ok\":true,\"guides\":[]}\\n'\n"
	if err := os.WriteFile(oldDevmap, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	receipt, err := Run(Options{
		Root:          root,
		Host:          "cursor",
		Mode:          ModeApply,
		DevmapBin:     oldDevmap,
		SelfBin:       fakeSelf,
		DevmapCommand: fakeDevmap,
	})
	if err != nil {
		t.Fatalf("Run with older devmap: %v", err)
	}
	got := mustRead(t, legacyPath)
	if string(got) != legacyCursorRule {
		t.Fatalf("legacy rule was modified or removed when devmap did not generate replacements:\n%s", got)
	}
	if receipt.Files[cursorRuleRel] != "needs_attention" {
		t.Fatalf("expected needs_attention for retained legacy rule, got %q", receipt.Files[cursorRuleRel])
	}
	var sawUpgradeNote bool
	for _, note := range receipt.Notes {
		if strings.Contains(note, "upgrade devmap") {
			sawUpgradeNote = true
			break
		}
	}
	if !sawUpgradeNote {
		t.Fatalf("expected upgrade note in receipt.Notes, got %v", receipt.Notes)
	}
}
