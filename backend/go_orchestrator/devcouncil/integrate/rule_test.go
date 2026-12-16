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
		if strings.Contains(cursorRule, phrase) {
			t.Fatalf("the rule still mandates the task loop: %q", phrase)
		}
	}
	for _, phrase := range []string{
		"no task lease",
		"opt-in",
		"components and modules",
		"Manvi",
	} {
		if !strings.Contains(cursorRule, phrase) {
			t.Fatalf("the rule no longer says the task loop is optional: %q missing", phrase)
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
		if !strings.Contains(cursorRule, phrase) {
			t.Fatalf("DevMap guidance lost %q", phrase)
		}
	}
}

// A gap goes through `devmap gap-record`. The rule once told agents to record
// a gap "in .devcouncil/codeintel/sessions/gaps.jsonl", a direct write the
// state directory refuses, so an agent following it was blocked.
func TestCursorRuleRecordsGapsThroughTheCommand(t *testing.T) {
	if !strings.Contains(cursorRule, "devmap gap-record --tool <tool> --gap-id <id> --reason <why>") {
		t.Fatalf("the rule must name the gap-record command:\n%s", cursorRule)
	}
	if strings.Contains(cursorRule, "record a gap in ") {
		t.Fatalf("the rule must not send agents to write the gap ledger by hand:\n%s", cursorRule)
	}
}

// The rule points only at commands that exist. `dev map query` was a Python
// verb; the Rust CLI has no `query` subcommand, so naming it sends an agent to
// a command that exits non-zero.
func TestCursorRuleNamesNoRetiredCommand(t *testing.T) {
	for _, retired := range []string{
		"dev map query",
		"dev graph query",
		"dev integrate cursor --apply",
		"GitNexus",
	} {
		if strings.Contains(cursorRule, retired) {
			t.Fatalf("the rule names a retired command or tool: %q", retired)
		}
	}
}

func TestCursorRuleIsAValidAlwaysAppliedMdc(t *testing.T) {
	if !strings.HasPrefix(cursorRule, "---\n") {
		t.Fatal("an .mdc rule opens with front matter")
	}
	rest := cursorRule[4:]
	end := strings.Index(rest, "\n---\n")
	if end < 0 {
		t.Fatal("front matter is unterminated, so Cursor reads the whole rule as YAML")
	}
	front := rest[:end]
	if !strings.Contains(front, "alwaysApply: true") {
		t.Fatalf("front matter must set alwaysApply: %q", front)
	}
	if !strings.Contains(front, "description:") {
		t.Fatalf("front matter must carry a description: %q", front)
	}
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

	// Both Cursor and Antigravity must carry gap-record, repo_path, and repository.root guidance.
	for name, rule := range map[string]string{
		"cursorRule":               cursorRule,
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
	if gotCursor, gotAg := sharedBody(cursorRule), sharedBody(antigravityRule); gotCursor != gotAg {
		t.Fatalf("Cursor and Antigravity shared rule bodies diverged.\n--- cursor ---\n%s\n--- antigravity ---\n%s", gotCursor, gotAg)
	}
}
