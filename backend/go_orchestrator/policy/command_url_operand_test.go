package policy

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

// The part of a web address after its scheme (`//host/path`) is not a file. The
// gate used to look it up as one: on Windows it is a network share, so judging
// `gh api https://host/x` opened a connection to the host the command named and
// outlasted the line's allowance.
//
// A POSIX system reads `//tmp/x` as /tmp/x, so an address spelled over a real
// folder shows whether the gate looks: each one here leads to credentials, and
// only a gate that goes to the disk can know.
func TestAWebAddressIsNotLookedUpAsAFile(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("`//tmp/x` names a network share on Windows, not a local folder")
	}
	root, outside := t.TempDir(), t.TempDir()
	if resolved, err := filepath.EvalSymlinks(outside); err != nil {
		t.Fatal(err)
	} else {
		outside = resolved
	}
	if strings.ContainsAny(outside, ":*?[ ") {
		t.Skipf("the temporary folder %q cannot be spelled in an address", outside)
	}
	if err := os.WriteFile(filepath.Join(outside, ".env"), []byte("TOKEN=x\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(".env", filepath.Join(outside, "page")); err != nil {
		t.Fatal(err)
	}

	// The control: the same places, named as files, are found.
	for _, operand := range []string{"/" + outside + "/page", "x:/" + outside + "/page", "/" + outside + "/.en?", "file:/" + outside + "/page"} {
		if reason, _ := secretOperandReason(operand, root, nil); reason == "" {
			t.Errorf("%q names credentials and was not refused", operand)
		}
	}

	for _, scheme := range []string{"https", "http", "HTTPS", "--url=https"} {
		for _, name := range []string{"page", ".en?", "p*?a=b", "page:8080/x"} {
			operand := scheme + ":/" + outside + "/" + name
			if reason, _ := secretOperandReason(operand, root, nil); reason != "" {
				t.Errorf("%q was looked up as a file: %s", operand, reason)
			}
		}
	}
}

// Not looking an address up does not stop its text being judged.
func TestAWebAddressIsStillJudgedByItsText(t *testing.T) {
	root := t.TempDir()
	for _, operand := range []string{"https://example.com/.env", "http://example.com/a/id_rsa", "--url=https://example.com/.env"} {
		if reason, _ := secretOperandReason(operand, root, nil); reason == "" {
			t.Errorf("%q spells a credential path and was not refused", operand)
		}
	}
	// Git reads such a word as a path outside the repository, address or not.
	for _, word := range []string{"https://example.com/a", "HEAD://example.com/a"} {
		if got := readOnlyOperandViolation(word, root, nil); !strings.Contains(got, "outside the repository") {
			t.Errorf("readOnlyOperandViolation(%q) = %q, want the outside-the-repository refusal", word, got)
		}
	}
}
