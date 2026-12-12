package store

import (
	"context"
	"errors"
	"slices"
	"testing"
)

// signals.record is deliberately NOT part of the Go profile client API. Its
// only writer is GitPulse calling the Rust dc-store in-process; nothing on the
// Go side calls it, so the Go client allowlist keeps it excluded while the Rust
// dispatcher and the dcstore CLI keep it.
func TestWorkbenchMethodsExcludeSignalsRecord(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "signals.record") {
		t.Fatal("WorkbenchMethods must not list signals.record: nothing on the Go client side writes CI signals")
	}
}

// store.vacuum rewrites the whole profile under the write lock; only the
// dcstore CLI starts it, never the Go store client.
func TestWorkbenchMethodsExcludeStoreVacuum(t *testing.T) {
	if slices.Contains(WorkbenchMethods(), "store.vacuum") {
		t.Fatal("WorkbenchMethods must not list store.vacuum: full profile vacuum is CLI-only")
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
