package integrate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// `.codex/config.toml` is the user's Codex configuration. `integrate codex
// --apply` replaced it with a one-line comment, deleting every
// `[mcp_servers.*]` table the user had, and registered nothing in exchange.
// It now gains DevCouncil's server, and every byte that was there survives.
func TestApplyKeepsAnExistingCodexConfigByteForByte(t *testing.T) {
	bin := devmapForTest(t)
	root := t.TempDir()
	path := filepath.Join(root, ".codex", "config.toml")
	mustMkdirAll(t, filepath.Dir(path))
	prior := "# mine\nmodel = \"o3\"\n\n[mcp_servers.mine]\ncommand = \"/opt/mine\"\nargs = [\"serve\"]\n"
	if err := os.WriteFile(path, []byte(prior), 0o644); err != nil {
		t.Fatal(err)
	}
	receipt := apply(t, bin, root, "codex")
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(string(got), prior) {
		t.Fatalf("apply rewrote the user's Codex config:\n--- before\n%s--- after\n%s", prior, got)
	}
	if !strings.Contains(string(got), "[mcp_servers.devcouncil]") || !strings.Contains(string(got), fakeSelf) {
		t.Fatalf("no DevCouncil server registered:\n%s", got)
	}
	if receipt.Files[".codex/config.toml"] != "wrote" {
		t.Fatalf("receipt does not record the write: %v", receipt.Files)
	}
}

// The class, not the case: replacing a file outright is only safe when the
// file on disk is one this command wrote. Anything else needs a merge.
func TestPlanWriteRefusesToReplaceAFileItDoesNotOwn(t *testing.T) {
	root := t.TempDir()
	rel := "notes/plain.txt"
	mustMkdirAll(t, filepath.Join(root, "notes"))
	prior := "someone else's file\n"
	if err := os.WriteFile(filepath.Join(root, rel), []byte(prior), 0o644); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	err := planWrite(mustOpenRoot(t, root), rel, []byte("ours\n"), ModeApply, receipt, nil)
	if err == nil {
		t.Fatalf("replaced an unowned file; receipt=%v", receipt.Files)
	}
	got, _ := os.ReadFile(filepath.Join(root, rel))
	if string(got) != prior {
		t.Fatalf("file changed despite the refusal: %q", got)
	}
	// Creating a file that is not there is still fine.
	fresh := "notes/new.txt"
	if err := planWrite(mustOpenRoot(t, root), fresh, []byte("ours\n"), ModeApply, receipt, nil); err != nil {
		t.Fatalf("refused to create a missing file: %v", err)
	}
}

// Legacy `.cursor/rules/devcouncil.mdc` is retired only when it is a rule
// DevCouncil wrote — in its last wording or an earlier one. A user's own rule
// that happens to carry the name is preserved untouched.
func TestLegacyCursorRuleRetiresOnlyARuleDevCouncilWrote(t *testing.T) {
	rel := ".cursor/rules/devcouncil.mdc"
	for name, tc := range map[string]struct {
		prior  string
		retire bool
	}{
		"last wording": {legacyCursorRule, true},
		"earlier wording": {"---\ndescription: DevCouncil task loop and navigation\nalwaysApply: true\n---\n\n" +
			"# DevCouncil\n\nUse DevCouncil MCP tools for status.\n", true},
		"user's own rule": {"---\ndescription: my team's conventions\nalwaysApply: true\n---\n\n# Ours\n", false},
		"no frontmatter":  {"# DevCouncil\n\nhand-written\n", false},
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			mustMkdirAll(t, filepath.Join(root, ".cursor", "rules"))
			if err := os.WriteFile(filepath.Join(root, rel), []byte(tc.prior), 0o644); err != nil {
				t.Fatal(err)
			}
			receipt := &Receipt{Files: map[string]string{}}
			err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, receipt)
			if err != nil {
				t.Fatalf("retireLegacyCursorRule: %v", err)
			}
			if tc.retire {
				if _, statErr := os.Stat(filepath.Join(root, rel)); !os.IsNotExist(statErr) {
					t.Fatalf("expected owned legacy rule to be removed, stat err=%v", statErr)
				}
				if receipt.Files[rel] != "removed" {
					t.Fatalf("receipt state = %q, want removed", receipt.Files[rel])
				}
				return
			}
			got, readErr := os.ReadFile(filepath.Join(root, rel))
			if readErr != nil || string(got) != tc.prior {
				t.Fatalf("user's rule changed or disappeared (err=%v): %q", readErr, got)
			}
			if receipt.Files[rel] != "not_ours" {
				t.Fatalf("receipt state = %q, want not_ours", receipt.Files[rel])
			}
			if len(receipt.Drifted()) != 0 {
				t.Fatalf("hand-written rule must not cause drift: %v", receipt.Drifted())
			}
		})
	}
}

// An owned legacy rule the user edited is still "ours" by its markers, so it
// is retired — and the lines they added are backed up beside it and named in
// the receipt. An unmodified legacy copy is retired cleanly without a backup.
func TestRetiringAnEditedLegacyRuleLeavesARecoverableBackup(t *testing.T) {
	rel := ".cursor/rules/devcouncil.mdc"
	root := t.TempDir()
	mustMkdirAll(t, filepath.Join(root, ".cursor", "rules"))
	edited := legacyCursorRule + "\nAlso: always run the linter first.\n"
	if err := os.WriteFile(filepath.Join(root, rel), []byte(edited), 0o644); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, receipt); err != nil {
		t.Fatal(err)
	}
	backup := receipt.Backups[rel]
	if backup == "" {
		t.Fatalf("the user's edit was retired with no backup; receipt=%+v", receipt)
	}
	saved, err := os.ReadFile(filepath.Join(root, backup))
	if err != nil || string(saved) != edited {
		t.Fatalf("backup %s does not hold the edited rule (err %v):\n%s", backup, err, saved)
	}
	if _, err := os.Stat(filepath.Join(root, rel)); !os.IsNotExist(err) {
		t.Fatalf("legacy rule still exists after retirement (stat err=%v)", err)
	}

	// A second run when the file is already gone is a clean no-op with no backup.
	again := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, again); err != nil {
		t.Fatal(err)
	}
	if len(again.Backups) != 0 || len(again.Files) != 0 {
		t.Fatalf("expected no-op on second run, got files=%v backups=%v", again.Files, again.Backups)
	}
}
