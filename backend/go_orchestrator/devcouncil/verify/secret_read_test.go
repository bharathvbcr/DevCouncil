package verify

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

const secretSection = "diff --git a/secrets/prod.py b/secrets/prod.py\n--- a/secrets/prod.py\n+++ b/secrets/prod.py\n" +
	"@@ -1 +1 @@\n-DB_PASSWORD = 'x'\n+DB_PASSWORD = 'hunter2'\n" +
	"diff --git a/credentials/npm.go b/credentials/npm.go\n--- a/credentials/npm.go\n+++ b/credentials/npm.go\n" +
	"@@ -1 +1 @@\n-package x\n+const token = \"npm_SECRETTOKEN\"\n"

const ordinarySection = "diff --git a/src/a.py b/src/a.py\n--- a/src/a.py\n+++ b/src/a.py\n" +
	"@@ -1 +1 @@\n-def f(): return 1\n+def f(): return 2\n"

// policy.WithholdSecretDiff withholds secret-path hunks while keeping ordinary
// file hunks intact.
func TestWithholdSecretDiffRedactsSecretPaths(t *testing.T) {
	redacted, withheld := policy.WithholdSecretDiff(secretSection + ordinarySection)
	if len(withheld) == 0 {
		t.Fatal("expected secret paths to be withheld")
	}
	for _, s := range []string{"hunter2", "npm_SECRETTOKEN", "secrets/prod.py", "credentials/npm.go"} {
		if strings.Contains(redacted, s) {
			t.Errorf("redacted diff still contains %q: %s", s, redacted)
		}
	}
	if !strings.Contains(redacted, "def f(): return 2") {
		t.Errorf("ordinary diff hunk was lost: %s", redacted)
	}
}

// dcverify scans the whole diff — its secret gate exists to see credentials —
// but a line it quotes from a secret path does not travel on in the gap.
func TestRigorEvidenceFromASecretPathIsWithheld(t *testing.T) {
	gaps := gapsFromFindings("T-SECRET", []dcverify.Finding{
		{Gate: dcverify.GateStubDetection, Severity: "blocking", Path: "secrets/prod.py", Line: 3,
			Evidence: "raise NotImplementedError('hunter2')", Message: "added a placeholder"},
		{Gate: dcverify.GateStubDetection, Severity: "blocking", Path: "src/a.py", Line: 4,
			Evidence: "raise NotImplementedError()", Message: "added a placeholder"},
	})
	if len(gaps) != 2 {
		t.Fatalf("want two gaps, got %+v", gaps)
	}
	if got := strings.Join(gaps[0].Evidence, "\n"); strings.Contains(got, "hunter2") ||
		!strings.Contains(got, "withheld: secret_path") || !strings.Contains(got, "secrets/prod.py:3") {
		t.Errorf("secret-path evidence was not withheld: %q", got)
	}
	if got := strings.Join(gaps[1].Evidence, "\n"); !strings.Contains(got, "NotImplementedError()") {
		t.Errorf("ordinary evidence was lost: %q", got)
	}
}
