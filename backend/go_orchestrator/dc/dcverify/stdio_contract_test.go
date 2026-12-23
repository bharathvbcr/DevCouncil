package dcverify

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

var dcverifyContractPath = filepath.Join("..", "..", "..", "..", "protocols", "dcverify", "stdio.v2.json")

type dcverifyContractDoc struct {
	Required map[string]string            `json:"required"`
	Nested   map[string]map[string]string `json:"nested"`
	Absent   []string                     `json:"absent"`
}

func loadDCVerifyContract(t *testing.T) (int, map[string]dcverifyContractDoc) {
	t.Helper()
	raw, err := os.ReadFile(dcverifyContractPath)
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		SchemaVersion int                            `json:"schema_version"`
		Documents     map[string]dcverifyContractDoc `json:"documents"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	if len(contract.Documents) == 0 {
		t.Fatal("protocols/dcverify/stdio.v2.json names no documents")
	}
	return contract.SchemaVersion, contract.Documents
}

func dcverifyJSONType(v any) string {
	switch v.(type) {
	case string:
		return "string"
	case float64:
		return "number"
	case bool:
		return "boolean"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	case nil:
		return "null"
	}
	return "unknown"
}

func dcverifyConforms(doc map[string]any, want dcverifyContractDoc) []string {
	var problems []string
	for field, typ := range want.Required {
		got, ok := doc[field]
		switch {
		case !ok:
			problems = append(problems, "missing "+field)
		case dcverifyJSONType(got) != typ:
			problems = append(problems, field+" is "+dcverifyJSONType(got)+", want "+typ)
		}
	}
	for field, inner := range want.Nested {
		obj, _ := doc[field].(map[string]any)
		for name, typ := range inner {
			if got, ok := obj[name]; !ok || dcverifyJSONType(got) != typ {
				problems = append(problems, field+"."+name+" is not "+typ)
			}
		}
	}
	for _, field := range want.Absent {
		if _, ok := doc[field]; ok {
			problems = append(problems, "must not carry "+field)
		}
	}
	return problems
}

func runDCVerify(t *testing.T, bin string, stdin string, args ...string) (map[string]any, int) {
	t.Helper()
	stdout, exit, err := testsupport.RunChild(t, bin, args, stdin)
	if err != nil {
		t.Fatalf("dcverify %v failed to execute: %v", args, err)
	}
	testsupport.AssertOneDiagnosedObject(t, "dcverify", args, stdout, exit)
	var doc map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(stdout), &doc); err != nil {
		t.Fatalf("dcverify %v wrote invalid JSON: %v (%q)", args, err, stdout)
	}
	return doc, exit
}

func TestDCVerifyStdioContractConformsDetectsDrift(t *testing.T) {
	want := dcverifyContractDoc{
		Required: map[string]string{"ok": "boolean", "files": "number"},
		Nested:   map[string]map[string]string{"substance": {"added_lines": "number"}},
	}
	if problems := dcverifyConforms(map[string]any{"ok": true}, want); len(problems) == 0 {
		t.Fatal("expected missing required field to fail")
	}
	if problems := dcverifyConforms(map[string]any{"ok": true, "files": "1", "substance": map[string]any{"added_lines": float64(1)}}, want); len(problems) == 0 {
		t.Fatal("expected retyped required field to fail")
	}
}

// TestTheLiveDCVerifyStdioContractReplay replays every document declared in
// protocols/dcverify/stdio.v2.json against the compiled dcverify binary.
func TestTheLiveDCVerifyStdioContractReplay(t *testing.T) {
	bin := testsupport.DCVerify(t)
	wantSchema, contract := loadDCVerifyContract(t)

	replayed := map[string]bool{}
	check := func(name string, doc map[string]any, exit, wantExit int) {
		t.Helper()
		want, ok := contract[name]
		if !ok {
			t.Fatalf("protocols/dcverify/stdio.v2.json has no %q document", name)
		}
		replayed[name] = true
		if exit != wantExit {
			t.Errorf("%s exited %d, want %d: %v", name, exit, wantExit, doc)
		}
		if problems := dcverifyConforms(doc, want); len(problems) > 0 {
			t.Errorf("%s departs from protocols/dcverify/stdio.v2.json: %v\n%v", name, problems, doc)
		}
	}

	doc, exit := runDCVerify(t, bin, "", "--version")
	check("version", doc, exit, 0)

	doc, exit = runDCVerify(t, bin, "", "health")
	check("health", doc, exit, 0)
	if got, ok := doc["schema_version"].(float64); !ok || int(got) != wantSchema {
		t.Errorf("health.schema_version = %v, contract declares %d", doc["schema_version"], wantSchema)
	}

	// check with valid unified diff
	root := t.TempDir()
	srcPath := filepath.Join(root, "src", "main.go")
	if err := os.MkdirAll(filepath.Dir(srcPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(srcPath, []byte("package main\nfunc hello() string { return \"hello\" }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	diff := "diff --git a/src/main.go b/src/main.go\n" +
		"--- a/src/main.go\n" +
		"+++ b/src/main.go\n" +
		"@@ -1,2 +1,2 @@\n" +
		" package main\n" +
		"-func hello() string { return \"world\" }\n" +
		"+func hello() string { return \"hello\" }\n"
	doc, exit = runDCVerify(t, bin, diff, "check", "--root", root, "--planned", "src/main.go")
	check("check", doc, exit, 0)
	if got, ok := doc["schema_version"].(float64); !ok || int(got) != wantSchema {
		t.Errorf("check.schema_version = %v, contract declares %d", doc["schema_version"], wantSchema)
	}

	// evidence-check against the canonical v1 fixture in rust/dc-evidence/fixtures/v1/.
	fixtureSrc := filepath.Join("..", "..", "..", "..", "rust", "dc-evidence", "fixtures", "v1")
	// macOS's temporary directory is behind a symlink, which dcverify refuses.
	evDir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"contract.json", "bundle.json", "note.txt"} {
		data, err := os.ReadFile(filepath.Join(fixtureSrc, name))
		if err != nil {
			t.Fatalf("read fixture %s: %v", name, err)
		}
		if err := os.WriteFile(filepath.Join(evDir, name), data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	expectedBytes, err := os.ReadFile(filepath.Join(fixtureSrc, "expected.json"))
	if err != nil {
		t.Fatalf("read fixture expected.json: %v", err)
	}
	var expected map[string]any
	if err := json.Unmarshal(expectedBytes, &expected); err != nil {
		t.Fatalf("parse fixture expected.json: %v", err)
	}
	doc, exit = runDCVerify(t, bin, "",
		"evidence-check",
		"--contract", filepath.Join(evDir, "contract.json"),
		"--bundle", filepath.Join(evDir, "bundle.json"),
		"--artifacts-root", evDir,
		"--expected-contract-sha256", expected["contract_sha256"].(string),
		"--expected-capability-sha256", expected["capability_sha256"].(string),
		"--expected-run-id", "run-1",
		"--expected-session-id", "desktop-1",
		"--expected-epoch", "1",
	)
	check("evidence_check", doc, exit, 0)

	// Error envelope: unknown command and unparseable diff must both exit 2 with ok:false and error.
	errDoc, exit := runDCVerify(t, bin, "", "unknown-command-for-contract-test")
	check("error_envelope", errDoc, exit, 2)
	if okVal, _ := errDoc["ok"].(bool); okVal {
		t.Fatalf("error_envelope reported ok:true: %v", errDoc)
	}
	if msg, _ := errDoc["error"].(string); strings.TrimSpace(msg) == "" {
		t.Fatalf("error_envelope carried empty error: %v", errDoc)
	}

	malformedDoc, exit := runDCVerify(t, bin, "not a unified diff at all\n", "check")
	check("error_envelope", malformedDoc, exit, 2)
	if okVal, _ := malformedDoc["ok"].(bool); okVal {
		t.Fatalf("malformed diff reported ok:true: %v", malformedDoc)
	}

	for name := range contract {
		if !replayed[name] {
			t.Errorf("protocols/dcverify/stdio.v2.json defines %q, but TestTheLiveDCVerifyStdioContractReplay did not replay it", name)
		}
	}
}
