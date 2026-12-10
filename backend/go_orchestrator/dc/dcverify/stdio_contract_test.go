package dcverify

import (
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestDCVerifyLiveStdioSchemaReplay(t *testing.T) {
	bin := testsupport.DCVerify(t)
	schemaPath := filepath.Join("..", "..", "..", "..", "protocols", "dcverify", "stdio.v1.schema.json")
	schema := testsupport.LoadJSONSchema(t, schemaPath)

	runAndValidate := func(label, pointer string, args []string, stdin string, wantExit int) {
		t.Helper()
		stdout, exit, err := testsupport.RunChild(t, bin, args, stdin)
		if err != nil {
			t.Fatalf("%s: run dcverify %v: %v", label, args, err)
		}
		if wantExit >= 0 && exit != wantExit {
			t.Fatalf("%s: dcverify %v exited %d (want %d): %s", label, args, exit, wantExit, stdout)
		}
		schema.AssertValidPointer(t, label, pointer, stdout)
	}

	runAndValidate("health", "#/properties/health", []string{"health"}, "", 0)
	runAndValidate("version", "#/properties/version", []string{"--version"}, "", 0)

	const sampleDiff = "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1,0 +1,3 @@\n+package main\n+\n+func Add(a, b int) int { return a + b }\n"
	runAndValidate("check", "#/properties/check", []string{"check", "--planned", "app.go"}, sampleDiff, 0)

	// Invalid evidence bundle still produces a structured error_envelope or evidence_check report.
	runAndValidate("error_envelope", "#/properties/error_envelope", []string{"unknown-cmd"}, "", 2)
}
