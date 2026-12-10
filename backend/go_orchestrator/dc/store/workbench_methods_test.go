package store

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"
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

// TestWorkbenchMethodsMatchRustDispatcher prevents drift between Go's static
// WorkbenchMethods() allowlist and Rust's workbench_request() dispatch table
// (except the two intentionally excluded host-boundary methods).
func TestWorkbenchMethodsMatchRustDispatcher(t *testing.T) {
	modPath := filepath.Join("..", "..", "..", "..", "rust", "dc-store", "src", "workbench", "mod.rs")
	raw, err := os.ReadFile(modPath)
	if err != nil {
		t.Fatalf("reading %s: %v", modPath, err)
	}
	src := string(raw)
	start := strings.Index(src, "pub fn workbench_request(")
	if start < 0 {
		t.Fatalf("could not locate workbench_request in %s", modPath)
	}
	end := strings.Index(src[start:], "unknown_method")
	if end < 0 {
		t.Fatalf("could not locate end of method allowlist in %s", modPath)
	}
	block := src[start : start+end]

	quoted := regexp.MustCompile(`"([a-z0-9_]+(?:\.[a-z0-9_]+)+)"`)
	rustMethods := map[string]bool{}
	for _, m := range quoted.FindAllStringSubmatch(block, -1) {
		rustMethods[m[1]] = true
	}
	if len(rustMethods) < 80 {
		t.Fatalf("parsed only %d methods from Rust workbench_request; parser may be broken", len(rustMethods))
	}

	excluded := map[string]bool{
		"signals.record": true,
		"store.vacuum":   true,
	}
	var want []string
	for method := range rustMethods {
		if !excluded[method] {
			want = append(want, method)
		}
	}
	sort.Strings(want)

	got := append([]string(nil), WorkbenchMethods()...)
	sort.Strings(got)
	if compact := slices.Compact(append([]string(nil), got...)); len(compact) != len(got) {
		t.Fatalf("WorkbenchMethods contains duplicate entries")
	}

	if !slices.Equal(got, want) {
		var missing, extra []string
		for _, m := range want {
			if !slices.Contains(got, m) {
				missing = append(missing, m)
			}
		}
		for _, m := range got {
			if !slices.Contains(want, m) {
				extra = append(extra, m)
			}
		}
		t.Fatalf("WorkbenchMethods drifted from rust/dc-store/src/workbench/mod.rs\n  missing: %v\n  extra:   %v", missing, extra)
	}
}

func TestWorkbenchReadinessAndOutboxPreviewEndToEnd(t *testing.T) {
	c := client(t)
	call := func(method, input string) json.RawMessage {
		t.Helper()
		res, err := c.Workbench(t.Context(), method, json.RawMessage(input))
		if err != nil {
			t.Fatalf("%s(%s): %v", method, input, err)
		}
		return res
	}

	call("repositories.put", `{"request_id":"r1","id":"repo-1","expected_revision":0,"name":"DevCouncil","identity_key":"local:repo-1"}`)
	call("workspaces.put", `{"request_id":"w1","id":"ws-1","expected_revision":0,"name":"Main","repository_ids":["repo-1"]}`)
	call("items.put", `{"request_id":"t1","id":"task-1","expected_revision":0,"title":"Parent task","description":"desc","repository_ids":["repo-1"],"primary_repository_id":"repo-1","home_workspace_id":"ws-1"}`)
	call("items.put", `{"request_id":"t2","id":"task-2","expected_revision":0,"title":"Blocked task","description":"desc","repository_ids":["repo-1"],"primary_repository_id":"repo-1","home_workspace_id":"ws-1"}`)

	// Single-ID items.readiness returns `item` with no `revision` and no `sequence`.
	single := call("items.readiness", `{"id":"task-1"}`)
	var singleReply struct {
		OK   bool `json:"ok"`
		Item struct {
			ID              string `json:"id"`
			Ready           bool   `json:"ready"`
			ReadinessReason string `json:"readiness_reason"`
		} `json:"item"`
	}
	if err := json.Unmarshal(single, &singleReply); err != nil {
		t.Fatalf("unmarshal single readiness: %v (%s)", err, single)
	}
	if !singleReply.OK || singleReply.Item.ID != "task-1" || !singleReply.Item.Ready || singleReply.Item.ReadinessReason != "ready" {
		t.Fatalf("unexpected single readiness reply: %s", single)
	}

	// Batch items.readiness returns `items`, `total`, and `truncated` (no `shown`/`has_more`/`next_cursor`/`sequence`).
	batch := call("items.readiness", `{"ids":["task-1","task-2"]}`)
	var batchReply struct {
		OK        bool `json:"ok"`
		Total     int  `json:"total"`
		Truncated bool `json:"truncated"`
		Items     []struct {
			ID string `json:"id"`
		} `json:"items"`
	}
	if err := json.Unmarshal(batch, &batchReply); err != nil {
		t.Fatalf("unmarshal batch readiness: %v (%s)", err, batch)
	}
	if !batchReply.OK || batchReply.Total != 2 || batchReply.Truncated || len(batchReply.Items) != 2 {
		t.Fatalf("unexpected batch readiness reply: %s", batch)
	}

	// outbox.preview returns `preview` with no `item`, `items`, or `sequence`.
	preview := call("outbox.preview", `{"task_id":"task-1","op":"create_issue","repo_slug":"org/repo"}`)
	var previewReply struct {
		OK      bool `json:"ok"`
		Preview struct {
			Op            string `json:"op"`
			RepoSlug      string `json:"repo_slug"`
			OutboundOptIn bool   `json:"outbound_opt_in"`
			CanEnqueue    bool   `json:"can_enqueue"`
			PayloadDigest string `json:"payload_digest"`
		} `json:"preview"`
	}
	if err := json.Unmarshal(preview, &previewReply); err != nil {
		t.Fatalf("unmarshal outbox.preview: %v (%s)", err, preview)
	}
	if !previewReply.OK || previewReply.Preview.Op != "create_issue" || previewReply.Preview.RepoSlug != "org/repo" || previewReply.Preview.PayloadDigest == "" {
		t.Fatalf("unexpected outbox.preview reply: %s", preview)
	}
}

func TestWorkbenchReplyShapeIsolation(t *testing.T) {
	previewRaw := []byte(`{"ok":true,"preview":{"op":"create_issue","outbound_opt_in":false,"can_enqueue":false}}`)
	readinessBatchRaw := []byte(`{"ok":true,"items":[{"id":"t1","ready":true,"readiness_reason":"ready"}],"total":1,"truncated":false}`)
	readinessSingleRaw := []byte(`{"ok":true,"item":{"id":"t1","ready":true,"readiness_reason":"ready"}}`)

	for name, raw := range map[string][]byte{
		"preview":         previewRaw,
		"readinessBatch":  readinessBatchRaw,
		"readinessSingle": readinessSingleRaw,
	} {
		if _, err := decodeWorkbenchReply(raw); err != nil {
			t.Fatalf("decodeWorkbenchReply(%s) failed unexpectedly: %v", name, err)
		}
	}

	parse := func(raw []byte) *workbenchReply {
		var w workbenchReply
		if err := json.Unmarshal(raw, &w); err != nil {
			t.Fatal(err)
		}
		return &w
	}

	// preview must only be accepted for outbox.preview.
	if err := validateWorkbenchMethodReply("outbox.preview", parse(previewRaw)); err != nil {
		t.Fatalf("outbox.preview should accept preview shape: %v", err)
	}
	if err := validateWorkbenchMethodReply("items.get", parse(previewRaw)); err == nil {
		t.Fatal("items.get must reject preview shape")
	}
	if err := validateWorkbenchMethodReply("outbox.list", parse(previewRaw)); err == nil {
		t.Fatal("outbox.list must reject preview shape")
	}

	// Batch readiness (with truncated, without shown/has_more/next_cursor) must be rejected for .list methods.
	if err := validateWorkbenchMethodReply("items.readiness", parse(readinessBatchRaw)); err != nil {
		t.Fatalf("items.readiness should accept batch readiness shape: %v", err)
	}
	if err := validateWorkbenchMethodReply("items.list", parse(readinessBatchRaw)); err == nil {
		t.Fatal("items.list must reject readiness batch shape")
	}

	// Unversioned readiness single item must be rejected for normal .get methods.
	if err := validateWorkbenchMethodReply("items.readiness", parse(readinessSingleRaw)); err != nil {
		t.Fatalf("items.readiness should accept single readiness shape: %v", err)
	}
	if err := validateWorkbenchMethodReply("items.get", parse(readinessSingleRaw)); err == nil {
		t.Fatal("items.get must reject unversioned readiness item")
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
