package store

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"testing"
)

// signals.record is deliberately NOT part of the Go profile API. An earlier
// revision listed it (and pinned that it was listed) so a Go host could report
// CI results; nothing on the Go side ever did. Its only writer is GitPulse,
// which calls the Rust dc-store in-process, and a Go host such as Manvi serve
// copies WorkbenchMethods() into the ops it serves, so listing it would hand
// every serve client a write that records CI results into task attention.
// Access like that is opt-in, so these tests reverse the earlier pin on
// purpose: the method stays out, and the Rust dispatcher and the dcstore CLI
// keep it.
func TestWorkbenchMethodsExcludeSignalsRecord(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "signals.record") {
		t.Fatal("WorkbenchMethods must not list signals.record: its only writer is GitPulse in-process, and a Go host would expose it to its clients")
	}
}

// store.vacuum rewrites the whole profile under the write lock; only the
// dcstore CLI starts it, never a Go host's clients.
func TestWorkbenchMethodsExcludeStoreVacuum(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "store.vacuum") {
		t.Fatal("WorkbenchMethods must not list store.vacuum: a Go host would let every serve client start a full rewrite of the profile")
	}
	c := New("/nonexistent/dcstore-must-never-run", "/nonexistent/store.db")
	_, err := c.Workbench(context.Background(), "store.vacuum", []byte(`{}`))
	var refusal *WorkbenchError
	if !errors.As(err, &refusal) || refusal.Code != "unknown_method" {
		t.Fatalf("store.vacuum must be refused by the allowlist before any spawn, got %v", err)
	}
}

// The allowlist check runs before any process is spawned, so a client whose
// binary does not exist still answers: an unknown_method refusal proves the
// call never reached the spawn path (which would fail with a different error).
func TestWorkbenchRefusesSignalsRecordBeforeSpawn(t *testing.T) {
	c := New("/nonexistent/dcstore-must-never-run", "/nonexistent/store.db")
	_, err := c.Workbench(context.Background(), "signals.record", []byte(`{}`))
	var refusal *WorkbenchError
	if !errors.As(err, &refusal) {
		t.Fatalf("signals.record must be refused by the allowlist, got %v", err)
	}
	if refusal.Code != "unknown_method" {
		t.Fatalf("refusal code = %q, want unknown_method", refusal.Code)
	}
}

func TestWorkbenchMethodSchemasParity(t *testing.T) {
	methods := WorkbenchMethods()
	schemas := WorkbenchMethodSchemas()
	if len(schemas) != len(methods) {
		t.Fatalf("WorkbenchMethodSchemas has %d entries, want %d (WorkbenchMethods)", len(schemas), len(methods))
	}
	for _, method := range methods {
		s, ok := schemas[method]
		if !ok {
			t.Errorf("WorkbenchMethodSchemas is missing %q", method)
			continue
		}
		if s.Method != method {
			t.Errorf("schema for %q has Method=%q", method, s.Method)
		}
		if !json.Valid(s.ParamsSchema) {
			t.Errorf("schema for %q has invalid ParamsSchema JSON", method)
		}
		if !json.Valid(s.ResultSchema) {
			t.Errorf("schema for %q has invalid ResultSchema JSON", method)
		}
		if len(s.Errors) == 0 {
			t.Errorf("schema for %q declares no errors", method)
		}
	}
	for method := range schemas {
		if !slices.Contains(methods, method) {
			t.Errorf("WorkbenchMethodSchemas declares %q which is not in WorkbenchMethods()", method)
		}
	}
}

func TestWorkbenchSchemasMatchRustSource(t *testing.T) {
	rustPath := filepath.Join("..", "..", "..", "..", "rust", "dc-store", "src", "workbench", "schemas.json")
	rustBytes, err := os.ReadFile(rustPath)
	if err != nil {
		t.Fatalf("read canonical dc-store schemas at %s: %v", rustPath, err)
	}
	if !bytes.Equal(bytes.TrimSpace(workbenchSchemasJSON), bytes.TrimSpace(rustBytes)) {
		t.Fatalf("workbench_schemas.json drifted from %s; copy rust/dc-store/src/workbench/schemas.json", rustPath)
	}
}

