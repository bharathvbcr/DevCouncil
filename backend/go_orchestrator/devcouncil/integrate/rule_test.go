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

func TestAntigravityRuleStaysIntactAndCarriesSharedGuidance(t *testing.T) {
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

	for name, rule := range map[string]string{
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
