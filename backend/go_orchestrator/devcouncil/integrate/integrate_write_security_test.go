package integrate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The Cursor rule is the one file this package still writes, and its path is
// repository content: `.cursor` arrives with a clone, and a tracked symlink is
// content too. Each test below wrote outside the repository, disclosed an
// outside file into it, or read without a bound before planWrite was rooted.
// The host documents DevMap writes carry the same contracts in
// `rust/devmap-cli/src/integrate.rs`
// (`a_linked_document_or_parent_is_refused_and_nothing_lands_outside`).

func TestCursorRuleRefusesSymlinkedConfigParent(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	mustMkdirAll(t, root)
	mustMkdirAll(t, filepath.Join(outside, "rules"))
	outsideRule := filepath.Join(outside, "rules", "devcouncil.mdc")
	if err := os.WriteFile(outsideRule, []byte(legacyCursorRule), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(outside, filepath.Join(root, ".cursor")); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, receipt); err == nil {
		t.Fatalf("accepted a symlinked .cursor instead of refusing; receipt=%v", receipt.Files)
	}
	if _, err := os.Stat(outsideRule); err != nil {
		t.Fatalf("removed a file outside the repository: %v", err)
	}
}

func TestCursorRuleRefusesSymlinkedLeaf(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	mustMkdirAll(t, filepath.Join(root, ".cursor", "rules"))
	secret := filepath.Join(base, "private.mdc")
	if err := os.WriteFile(secret, []byte(legacyCursorRule), 0o600); err != nil {
		t.Fatal(err)
	}
	leaf := filepath.Join(root, filepath.FromSlash(cursorRuleRel))
	if err := os.Symlink(secret, leaf); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, receipt); err == nil {
		t.Fatalf("operated through a symlinked rule instead of refusing; receipt=%v", receipt.Files)
	}
	info, err := os.Lstat(leaf)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode()&os.ModeSymlink == 0 {
		t.Fatal("replaced the tracked symlink")
	}
	if body, _ := os.ReadFile(secret); string(body) != legacyCursorRule {
		t.Fatalf("the linked file changed: %q", body)
	}
}

func TestPlanWriteBoundsTheRead(t *testing.T) {
	root := t.TempDir()
	mustMkdirAll(t, filepath.Join(root, ".cursor", "rules"))
	big := []byte(legacyCursorRule + strings.Repeat(" ", maxHostConfigBytes+(1<<20)))
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(cursorRuleRel)), big, 0o644); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeCheck, receipt); err == nil {
		t.Fatalf("read an oversized file without a bound; receipt=%v", receipt.Files)
	}
}

// An ordinary repository with an unmodified legacy rule retires cleanly without
// leaving temporary or backup files behind.
func TestCursorRuleRetiresOrdinaryRepository(t *testing.T) {
	root := t.TempDir()
	mustMkdirAll(t, filepath.Join(root, ".cursor", "rules"))
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(cursorRuleRel)), []byte(legacyCursorRule), 0o644); err != nil {
		t.Fatal(err)
	}
	receipt := &Receipt{Files: map[string]string{}}
	if err := retireLegacyCursorRule(mustOpenRoot(t, root), ModeApply, receipt); err != nil {
		t.Fatalf("retireLegacyCursorRule: %v", err)
	}
	if receipt.Files[cursorRuleRel] != "removed" {
		t.Fatalf("receipt says %q, want \"removed\"", receipt.Files[cursorRuleRel])
	}
	if _, err := os.Lstat(filepath.Join(root, filepath.FromSlash(cursorRuleRel))); !os.IsNotExist(err) {
		t.Fatalf("legacy rule still exists: %v", err)
	}
	entries, err := os.ReadDir(filepath.Join(root, ".cursor", "rules"))
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		if strings.Contains(e.Name(), ".devcouncil-tmp-") {
			t.Fatalf("left a temporary behind: %s", e.Name())
		}
	}
}

func mustMkdirAll(t *testing.T, p string) {
	t.Helper()
	if err := os.MkdirAll(p, 0o755); err != nil {
		t.Fatal(err)
	}
}

func mustOpenRoot(t *testing.T, p string) *os.Root {
	t.Helper()
	root, err := os.OpenRoot(p)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = root.Close() })
	return root
}
