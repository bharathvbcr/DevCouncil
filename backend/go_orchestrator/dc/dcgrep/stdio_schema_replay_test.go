package dcgrep

import (
	"encoding/json"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestDCGrepLiveStdioSchemaReplay(t *testing.T) {
	bin := testsupport.DCGrep(t)
	schemaPath := filepath.Join("..", "..", "..", "..", "protocols", "dcgrep", "stdio.v1.schema.json")
	schema := testsupport.LoadJSONSchema(t, schemaPath)

	root := scratchRepo(t, map[string]string{
		"main.go": "package main\n\nfunc greet() string { return \"hello world\" }\n",
		"note.md": "# Greeting\nSays hello world.\n",
	})

	runAndValidate := func(label, pointer string, args []string, stdin string, wantExit int) {
		t.Helper()
		stdout, exit, err := testsupport.RunChild(t, bin, args, stdin)
		if err != nil {
			t.Fatalf("%s: run dcgrep %v: %v", label, args, err)
		}
		if wantExit >= 0 && exit != wantExit {
			t.Fatalf("%s: dcgrep %v exited %d (want %d): %s", label, args, exit, wantExit, stdout)
		}
		schema.AssertValidPointer(t, label, pointer, stdout)
	}

	mustJSON := func(v any) string {
		t.Helper()
		b, err := json.Marshal(v)
		if err != nil {
			t.Fatal(err)
		}
		return string(b)
	}

	runAndValidate("health", "#/properties/health", []string{"health"}, "", 0)
	runAndValidate("version", "#/properties/version", []string{"--version"}, "", 0)

	searchReq := mustJSON(map[string]any{"root": root, "pattern": "hello"})
	schema.AssertValidPointer(t, "search_request", "#/properties/search_request", []byte(searchReq))
	runAndValidate("search_response", "#/properties/search_response", []string{"search"}, searchReq, 0)

	filesReq := mustJSON(map[string]any{"root": root})
	schema.AssertValidPointer(t, "files_request", "#/properties/files_request", []byte(filesReq))
	runAndValidate("files_response", "#/properties/files_response", []string{"files"}, filesReq, 0)

	indexReq := mustJSON(map[string]any{"root": root})
	schema.AssertValidPointer(t, "index_request", "#/properties/index_request", []byte(indexReq))
	runAndValidate("index_response", "#/properties/index_response", []string{"index"}, indexReq, 0)

	rankReq := mustJSON(map[string]any{"root": root, "query": "hello world"})
	schema.AssertValidPointer(t, "rank_request", "#/properties/rank_request", []byte(rankReq))
	runAndValidate("rank_response", "#/properties/rank_response", []string{"rank"}, rankReq, 0)

	runAndValidate("error_envelope", "#/properties/error_envelope", []string{"unknown-cmd"}, "", 2)
}
