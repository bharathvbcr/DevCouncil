package store

import (
	"context"
	"encoding/json"
	"fmt"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestWorkbenchMethodsExcludeContinueReceipts(t *testing.T) {
	methods := WorkbenchMethods()
	for _, m := range []string{"runs.continue_receipt.put", "runs.continue_receipt.get"} {
		if slices.Contains(methods, m) {
			t.Fatalf("WorkbenchMethods must not expose %q directly to external serve clients", m)
		}
	}
}

func TestRecordAndGetContinueReceiptRoundTrip(t *testing.T) {
	c := client(t)
	t.Cleanup(c.Close)
	repoDir := t.TempDir()
	resolvedRepo, err := filepath.EvalSymlinks(repoDir)
	if err != nil {
		t.Fatal(err)
	}

	ctx := context.Background()
	if _, err := c.Workbench(ctx, "repositories.put", json.RawMessage(fmt.Sprintf(
		`{"id":"repo","request_id":"r1","expected_revision":0,"name":"Repo","identity_key":%q}`,
		"local:"+resolvedRepo,
	))); err != nil {
		t.Fatalf("repositories.put: %v", err)
	}
	if _, err := c.Workbench(ctx, "items.put", json.RawMessage(
		`{"id":"task","request_id":"t1","expected_revision":0,"title":"Task","repository_ids":["repo"],"primary_repository_id":"repo","status":"ready","position":1}`,
	)); err != nil {
		t.Fatalf("items.put: %v", err)
	}
	if _, err := c.Workbench(ctx, "runs.prepare", json.RawMessage(fmt.Sprintf(
		`{"id":"run","request_id":"p1","expected_revision":0,"kind":"managed","task_id":"task","source_revision":1,"repository_id":"repo","repository_revision":1,"provider":"codex","permission_mode":"ask","cwd":%q,"git_dir":%q,"git_common_dir":%q,"head_oid":null}`,
		resolvedRepo, resolvedRepo, resolvedRepo,
	))); err != nil {
		t.Fatalf("runs.prepare: %v", err)
	}

	// Missing receipt returns (zero, false, nil).
	if _, found, err := c.GetContinueReceipt(ctx, "run", "missing"); err != nil || found {
		t.Fatalf("GetContinueReceipt(missing) = found:%v err:%v, want false/nil", found, err)
	}

	digest := strings.Repeat("a", 64)
	want := ContinueReceipt{
		RunID:        "run",
		RequestID:    "req-1",
		Digest:       digest,
		Turn:         2,
		MaxTurns:     4,
		State:        "unresolved",
		ErrorCode:    "E_CONTINUE_UNRESOLVED",
		ErrorMessage: "delivery ambiguous",
	}
	if err := c.RecordContinueReceipt(ctx, want); err != nil {
		t.Fatalf("RecordContinueReceipt: %v", err)
	}

	// Simulate a daemon restart by opening a fresh client on the same SQLite DB.
	c.Close()
	c2 := New(c.Binary, c.DB)
	t.Cleanup(c2.Close)

	got, found, err := c2.GetContinueReceipt(ctx, "run", "req-1")
	if err != nil || !found {
		t.Fatalf("GetContinueReceipt after restart = found:%v err:%v", found, err)
	}
	if got.RunID != want.RunID || got.RequestID != want.RequestID || got.Digest != want.Digest ||
		got.Turn != want.Turn || got.MaxTurns != want.MaxTurns || got.State != want.State ||
		got.ErrorCode != want.ErrorCode || got.ErrorMessage != want.ErrorMessage {
		t.Fatalf("got receipt %+v, want %+v", got, want)
	}
}
