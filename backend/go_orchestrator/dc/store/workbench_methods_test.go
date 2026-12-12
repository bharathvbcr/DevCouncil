package store

import (
	"context"
	"errors"
	"slices"
	"testing"
)

// signals.record is deliberately NOT part of the Go profile API. Its only
// writer is Waylode calling the Rust dc-store in-process, and nothing on the
// Go side calls it. Access like that is opt-in, so these tests pin that the
// method stays out of WorkbenchMethods while the Rust dispatcher and the
// dcstore CLI keep it.
func TestWorkbenchMethodsExcludeSignalsRecord(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "signals.record") {
		t.Fatal("WorkbenchMethods must not list signals.record: its only writer is Waylode in-process")
	}
}

// store.vacuum rewrites the whole profile under the write lock; only the
// dcstore CLI starts it, never the Go store client.
func TestWorkbenchMethodsExcludeStoreVacuum(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "store.vacuum") {
		t.Fatal("WorkbenchMethods must not list store.vacuum: only the dcstore CLI may start a full profile rewrite")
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
