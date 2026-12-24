//go:build windows

package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func createPolicyJunction(t *testing.T, link, target string) {
	t.Helper()
	out, err := exec.Command("cmd", "/c", "mklink", "/J", link, target).CombinedOutput()
	if err != nil {
		t.Skipf("mklink /J unavailable: %v: %s", err, out)
	}
}

func TestNormalizeRepoPathBlocksExternalJunction(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(outside, "target.txt"), []byte("secret"), 0o600); err != nil {
		t.Fatal(err)
	}

	junction := filepath.Join(repo, "escape")
	createPolicyJunction(t, junction, outside)

	// Existing file through an external directory junction must be reported outside.
	if rel, outsideRoot := NormalizeRepoPath(repo, "escape/target.txt"); !outsideRoot {
		t.Fatalf("NormalizeRepoPath(escape/target.txt) = (%q, false), want outside=true", rel)
	}
	// Non-existent new file through an external directory junction must also be outside.
	if rel, outsideRoot := NormalizeRepoPath(repo, "escape/newfile.txt"); !outsideRoot {
		t.Fatalf("NormalizeRepoPath(escape/newfile.txt) = (%q, false), want outside=true", rel)
	}
	// So must a pattern behind it, and a name that is invalid but no pattern.
	for _, raw := range []string{"escape/*.txt", "escape/?.txt", "a|b.txt", "a<b.txt"} {
		if rel, outsideRoot := NormalizeRepoPath(repo, raw); !outsideRoot {
			t.Fatalf("NormalizeRepoPath(%s) = (%q, false), want outside=true", raw, rel)
		}
	}
	// The junction itself must be reported outside.
	if rel, outsideRoot := NormalizeRepoPath(repo, "escape"); !outsideRoot {
		t.Fatalf("NormalizeRepoPath(escape) = (%q, false), want outside=true", rel)
	}

	// Dangling junction pointing to a removed external directory must also be refused.
	gone := filepath.Join(base, "gone")
	if err := os.MkdirAll(gone, 0o755); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(repo, "dangling")
	createPolicyJunction(t, dangling, gone)
	if err := os.Remove(gone); err != nil {
		t.Fatal(err)
	}
	if rel, outsideRoot := NormalizeRepoPath(repo, "dangling/payload.txt"); !outsideRoot {
		t.Fatalf("NormalizeRepoPath(dangling/payload.txt) = (%q, false), want outside=true", rel)
	}
	if rel, outsideRoot := NormalizeRepoPath(repo, "dangling/*.txt"); !outsideRoot {
		t.Fatalf("NormalizeRepoPath(dangling/*.txt) = (%q, false), want outside=true", rel)
	}
}

func TestIsOutsideCredentialTargetResolvesJunction(t *testing.T) {
	base := t.TempDir()
	sshDir := filepath.Join(base, ".ssh")
	if err := os.MkdirAll(sshDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sshDir, "id_rsa"), []byte("key"), 0o600); err != nil {
		t.Fatal(err)
	}
	alias := filepath.Join(base, "innocent")
	createPolicyJunction(t, alias, sshDir)

	if !isOutsideCredentialTarget(filepath.Join(alias, "id_rsa")) {
		t.Fatalf("isOutsideCredentialTarget failed to detect credential reached through Windows junction")
	}
}

func TestProtectedHardLinkBlocksExternalHardLinkDespiteJunction(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	extFile := filepath.Join(outside, "ext.txt")
	if err := os.WriteFile(extFile, []byte("shared"), 0o600); err != nil {
		t.Fatal(err)
	}
	inRepo := filepath.Join(repo, "alias.txt")
	if err := os.Link(extFile, inRepo); err != nil {
		t.Skipf("hard links unavailable: %v", err)
	}

	// Plant a junction inside the repo pointing to outside; protectedHardLink
	// must NOT traverse the junction and count outside/ext.txt as in-repo.
	createPolicyJunction(t, filepath.Join(repo, "j_out"), outside)

	kind, reason := protectedHardLink(matching{m: GoMatcher}, repo, "alias.txt", false, nil)
	if kind == hardLinkNone {
		t.Fatalf("protectedHardLink returned hardLinkNone for externally hard-linked file with junction present (reason=%q)", reason)
	}
}
