package dcgrep

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

var dcgrepContractPath = filepath.Join("..", "..", "..", "..", "protocols", "dcgrep", "stdio.v1.json")

type dcgrepContractDoc struct {
	Required map[string]string            `json:"required"`
	Nested   map[string]map[string]string `json:"nested"`
	Absent   []string                     `json:"absent"`
}

func loadDCGrepContract(t *testing.T) (int, map[string]dcgrepContractDoc) {
	t.Helper()
	raw, err := os.ReadFile(dcgrepContractPath)
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		SchemaVersion int                          `json:"schema_version"`
		Documents     map[string]dcgrepContractDoc `json:"documents"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	if len(contract.Documents) == 0 {
		t.Fatal("protocols/dcgrep/stdio.v1.json names no documents")
	}
	return contract.SchemaVersion, contract.Documents
}

func dcgrepJSONType(v any) string {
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

func dcgrepConforms(doc map[string]any, want dcgrepContractDoc) []string {
	var problems []string
	for field, typ := range want.Required {
		got, ok := doc[field]
		switch {
		case !ok:
			problems = append(problems, "missing "+field)
		case dcgrepJSONType(got) != typ:
			problems = append(problems, field+" is "+dcgrepJSONType(got)+", want "+typ)
		}
	}
	for field, inner := range want.Nested {
		obj, _ := doc[field].(map[string]any)
		for name, typ := range inner {
			if got, ok := obj[name]; !ok || dcgrepJSONType(got) != typ {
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

func runDCGrep(t *testing.T, bin string, stdin string, args ...string) (map[string]any, int) {
	t.Helper()
	stdout, exit, err := testsupport.RunChild(t, bin, args, stdin)
	if err != nil {
		t.Fatalf("dcgrep %v failed to execute: %v", args, err)
	}
	testsupport.AssertOneDiagnosedObject(t, "dcgrep", args, stdout, exit)
	var doc map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(stdout), &doc); err != nil {
		t.Fatalf("dcgrep %v wrote invalid JSON: %v (%q)", args, err, stdout)
	}
	return doc, exit
}

func TestDCGrepStdioContractConformsDetectsDrift(t *testing.T) {
	want := dcgrepContractDoc{
		Required: map[string]string{"ok": "boolean", "count": "number"},
		Nested:   map[string]map[string]string{"skipped": {"binary": "number"}},
	}
	if problems := dcgrepConforms(map[string]any{"ok": true}, want); len(problems) == 0 {
		t.Fatal("expected missing required field to fail")
	}
	if problems := dcgrepConforms(map[string]any{"ok": true, "count": "0", "skipped": map[string]any{"binary": float64(0)}}, want); len(problems) == 0 {
		t.Fatal("expected retyped required field to fail")
	}
}

// TestTheLiveDCGrepStdioContractReplay replays every document declared in
// protocols/dcgrep/stdio.v1.json against the compiled dcgrep binary.
func TestTheLiveDCGrepStdioContractReplay(t *testing.T) {
	bin := testsupport.DCGrep(t)
	wantSchema, contract := loadDCGrepContract(t)
	root := scratchRepo(t, map[string]string{
		"src/main.go": "package main\nfunc hello() string { return \"world\" }\n",
	})

	replayed := map[string]bool{}
	check := func(name string, doc map[string]any, exit, wantExit int) {
		t.Helper()
		want, ok := contract[name]
		if !ok {
			t.Fatalf("protocols/dcgrep/stdio.v1.json has no %q document", name)
		}
		replayed[name] = true
		if exit != wantExit {
			t.Errorf("%s exited %d, want %d: %v", name, exit, wantExit, doc)
		}
		if problems := dcgrepConforms(doc, want); len(problems) > 0 {
			t.Errorf("%s departs from protocols/dcgrep/stdio.v1.json: %v\n%v", name, problems, doc)
		}
	}

	doc, exit := runDCGrep(t, bin, "", "--version")
	check("version", doc, exit, 0)

	doc, exit = runDCGrep(t, bin, "", "health")
	check("health", doc, exit, 0)
	if got := int(doc["schema_version"].(float64)); got != wantSchema {
		t.Errorf("health.schema_version = %d, contract declares %d", got, wantSchema)
	}

	searchReq, _ := json.Marshal(map[string]any{"pattern": "hello", "root": root})
	doc, exit = runDCGrep(t, bin, string(searchReq), "search")
	check("search", doc, exit, 0)

	filesReq, _ := json.Marshal(map[string]any{"root": root})
	doc, exit = runDCGrep(t, bin, string(filesReq), "files")
	check("files", doc, exit, 0)

	indexReq, _ := json.Marshal(map[string]any{"root": root})
	doc, exit = runDCGrep(t, bin, string(indexReq), "index")
	check("index", doc, exit, 0)

	rankReq, _ := json.Marshal(map[string]any{"query": "hello", "root": root})
	doc, exit = runDCGrep(t, bin, string(rankReq), "rank")
	check("rank", doc, exit, 0)

	// Error envelope: unknown command and invalid regex must exit 2 with ok:false and error.
	errDoc, exit := runDCGrep(t, bin, "", "unknown-command-for-contract-test")
	check("error_envelope", errDoc, exit, 2)
	if okVal, _ := errDoc["ok"].(bool); okVal {
		t.Fatalf("error_envelope reported ok:true: %v", errDoc)
	}
	if msg, _ := errDoc["error"].(string); strings.TrimSpace(msg) == "" {
		t.Fatalf("error_envelope carried empty error: %v", errDoc)
	}

	badRegexReq, _ := json.Marshal(map[string]any{"pattern": "[unclosed", "root": root})
	badRegexDoc, exit := runDCGrep(t, bin, string(badRegexReq), "search")
	check("error_envelope", badRegexDoc, exit, 2)
	if okVal, _ := badRegexDoc["ok"].(bool); okVal {
		t.Fatalf("invalid regex reported ok:true: %v", badRegexDoc)
	}

	for name := range contract {
		if !replayed[name] {
			t.Errorf("protocols/dcgrep/stdio.v1.json defines %q, but TestTheLiveDCGrepStdioContractReplay did not replay it", name)
		}
	}
}
