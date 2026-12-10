package store

import (
	"bufio"
	"bytes"
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

var dcstoreContractPath = filepath.Join("..", "..", "..", "..", "protocols", "dcstore", "stdio.v1.json")

type dcstoreContractDoc struct {
	Required map[string]string            `json:"required"`
	Nested   map[string]map[string]string `json:"nested"`
	Absent   []string                     `json:"absent"`
}

func loadDCStoreContract(t *testing.T) (int, map[string]dcstoreContractDoc) {
	t.Helper()
	raw, err := os.ReadFile(dcstoreContractPath)
	if err != nil {
		t.Fatal(err)
	}
	var contract struct {
		SchemaVersion int                           `json:"schema_version"`
		Documents     map[string]dcstoreContractDoc `json:"documents"`
	}
	if err := json.Unmarshal(raw, &contract); err != nil {
		t.Fatal(err)
	}
	if len(contract.Documents) == 0 {
		t.Fatal("protocols/dcstore/stdio.v1.json names no documents")
	}
	return contract.SchemaVersion, contract.Documents
}

func dcstoreJSONType(v any) string {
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

func dcstoreConforms(doc map[string]any, want dcstoreContractDoc) []string {
	var problems []string
	for field, typ := range want.Required {
		got, ok := doc[field]
		switch {
		case !ok:
			problems = append(problems, "missing "+field)
		case dcstoreJSONType(got) != typ:
			problems = append(problems, field+" is "+dcstoreJSONType(got)+", want "+typ)
		}
	}
	for field, inner := range want.Nested {
		obj, _ := doc[field].(map[string]any)
		for name, typ := range inner {
			if got, ok := obj[name]; !ok || dcstoreJSONType(got) != typ {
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

func runDCStore(t *testing.T, bin string, args ...string) (map[string]any, int) {
	t.Helper()
	stdout, exit, err := testsupport.RunChild(t, bin, args, "")
	if err != nil {
		t.Fatalf("dcstore %v failed to execute: %v", args, err)
	}
	testsupport.AssertOneDiagnosedObject(t, "dcstore", args, stdout, exit)
	var doc map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(stdout), &doc); err != nil {
		t.Fatalf("dcstore %v wrote invalid JSON: %v (%q)", args, err, stdout)
	}
	return doc, exit
}

func TestDCStoreStdioContractConformsDetectsDrift(t *testing.T) {
	want := dcstoreContractDoc{
		Required: map[string]string{"ok": "boolean", "schema_version": "number"},
	}
	if problems := dcstoreConforms(map[string]any{"ok": true}, want); len(problems) == 0 {
		t.Fatal("expected missing required field to fail")
	}
	if problems := dcstoreConforms(map[string]any{"ok": true, "schema_version": "11"}, want); len(problems) == 0 {
		t.Fatal("expected retyped required field to fail")
	}
}

// TestTheLiveDCStoreStdioContractReplay replays every document declared in
// protocols/dcstore/stdio.v1.json against the compiled dcstore binary, plus
// exercises the live serve framing version handshake and mismatch rejection.
func TestTheLiveDCStoreStdioContractReplay(t *testing.T) {
	bin := testsupport.DCStore(t)
	wantSchema, contract := loadDCStoreContract(t)
	db := filepath.Join(t.TempDir(), "state.sqlite")

	replayed := map[string]bool{}
	check := func(name string, doc map[string]any, exit, wantExit int) {
		t.Helper()
		want, ok := contract[name]
		if !ok {
			t.Fatalf("protocols/dcstore/stdio.v1.json has no %q document", name)
		}
		replayed[name] = true
		if exit != wantExit {
			t.Errorf("%s exited %d, want %d: %v", name, exit, wantExit, doc)
		}
		if problems := dcstoreConforms(doc, want); len(problems) > 0 {
			t.Errorf("%s departs from protocols/dcstore/stdio.v1.json: %v\n%v", name, problems, doc)
		}
	}

	// Version & bootstrap
	doc, exit := runDCStore(t, bin, "--version")
	check("version", doc, exit, 0)

	// `ready` and `health` are read-only probes: they never create a missing
	// store, because a database conjured from a mistyped path answers every
	// question with an empty-but-healthy store. Both refuse with the error
	// envelope before the store exists.
	doc, exit = runDCStore(t, bin, "--db", db, "ready")
	check("error_envelope", doc, exit, 2)
	doc, exit = runDCStore(t, bin, "--db", db, "health")
	check("error_envelope", doc, exit, 2)
	if _, err := os.Stat(db); !os.IsNotExist(err) {
		t.Fatalf("a read-only probe created the store at %s (stat err %v)", db, err)
	}

	// A writing command creates the store on first use.
	doc, exit = runDCStore(t, bin, "--db", db, "local-repository")
	check("local_repository", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "ready")
	check("ready", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "health")
	check("health", doc, exit, 0)
	if got, ok := doc["schema_version"].(float64); !ok || int(got) != wantSchema {
		t.Errorf("health.schema_version = %v, contract declares %d", doc["schema_version"], wantSchema)
	}

	doc, exit = runDCStore(t, bin, "--db", db, "list")
	check("list", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "task", "--task", "TASK-CONTRACT-1")
	check("task", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "active", "--task", "TASK-CONTRACT-1")
	check("active", doc, exit, 0)

	// Seed a workbench task before exercising lease acquire/renew/release.
	c := New(bin, db)
	t.Cleanup(c.Close)
	seedTask(t, c, "TASK-CONTRACT-1")

	// Lease lifecycle: acquire, conflict, diagnose, renew, scope-append, release, renew-expired
	acq, exit := runDCStore(t, bin, "--db", db, "acquire", "--task", "TASK-CONTRACT-1", "--owner", "builder-1", "--ttl-seconds", "300")
	check("acquire", acq, exit, 0)
	leaseObj, _ := acq["lease"].(map[string]any)
	token, _ := leaseObj["token"].(string)
	if token == "" {
		t.Fatalf("acquire returned empty token: %v", acq)
	}

	doc, exit = runDCStore(t, bin, "--db", db, "acquire", "--task", "TASK-CONTRACT-1", "--owner", "builder-2", "--ttl-seconds", "300")
	check("acquire_conflict", doc, exit, 0)
	if okVal, _ := doc["ok"].(bool); okVal {
		t.Fatalf("acquire_conflict must report ok:false: %v", doc)
	}

	doc, exit = runDCStore(t, bin, "--db", db, "diagnose", "--task", "TASK-CONTRACT-1", "--token", token)
	check("diagnose", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "renew", "--task", "TASK-CONTRACT-1", "--token", token, "--ttl-seconds", "600")
	check("renew", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "scope-append", "--task", "TASK-CONTRACT-1", "--token", token, "--expected", "[]", "--appended", `["src/a.go"]`)
	check("scope_append", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "release", "--task", "TASK-CONTRACT-1", "--token", token)
	check("release", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "renew", "--task", "TASK-CONTRACT-1", "--token", token, "--ttl-seconds", "60")
	check("renew_expired", doc, exit, 0)

	// Evidence, reviews, requirements
	doc, exit = runDCStore(t, bin, "--db", db, "evidence-append", "--type", "probe", "--task", "TASK-CONTRACT-1", "--data", `{"ok":true}`)
	check("evidence_append", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "evidence-list", "--task", "TASK-CONTRACT-1")
	check("evidence_list", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "review-append", "--task", "TASK-CONTRACT-1", "--acceptance-criterion-id", "AC-1", "--subject-hash", "abc123", "--record", `{"verdict":"pass"}`)
	check("review_append", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "reviews", "--task", "TASK-CONTRACT-1")
	check("reviews", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "requirements", "--task", "TASK-CONTRACT-1")
	check("requirements", doc, exit, 0)

	// Gaps & gap history
	doc, exit = runDCStore(t, bin, "--db", db, "gap-upsert", "--id", "GAP-1", "--gap-type", "missing_test", "--description", "contract gap", "--task", "TASK-CONTRACT-1")
	check("gap_upsert", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "gaps", "--task", "TASK-CONTRACT-1")
	check("gaps", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "gap-history", "--task", "TASK-CONTRACT-1")
	check("gap_history", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "gaps-replace", "--task", "TASK-CONTRACT-1", "--wire", encodeVerificationWire(nil, nil))
	check("gaps_replace", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "gaps-clear", "--task", "TASK-CONTRACT-1")
	check("gaps_clear", doc, exit, 0)

	// Verification runs & handoffs
	doc, exit = runDCStore(t, bin, "--db", db, "run-record", "--id", "RUN-1", "--task", "TASK-CONTRACT-1", "--sandbox", "local", "--status", "passed", "--started-at", "2026-01-01T00:00:00Z")
	check("run_record", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "runs", "--task", "TASK-CONTRACT-1")
	check("runs", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "run-get", "--id", "RUN-1")
	check("run_get", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "handoff", "--id", "HO-1", "--task", "TASK-CONTRACT-1", "--from-agent", "a", "--to-agent", "b", "--run-id", "RUN-1", "--manifest-path", "/tmp/m.json", "--status", "ready", "--created-at", "2026-01-01T00:00:00Z")
	check("handoff", doc, exit, 0)

	doc, exit = runDCStore(t, bin, "--db", db, "handoff-get", "--id", "HO-1")
	check("handoff_get", doc, exit, 0)

	// Workbench RPC
	doc, exit = runDCStore(t, bin, "--db", db, "work", "--method", "work.list", "--input", `{}`)
	check("work", doc, exit, 0)

	// Error envelope (non-zero exit with ok:false and non-empty error)
	errDoc, exit := runDCStore(t, bin, "--db", db, "unknown-command-for-contract-test")
	check("error_envelope", errDoc, exit, 2)
	if okVal, _ := errDoc["ok"].(bool); okVal {
		t.Fatalf("error_envelope reported ok:true: %v", errDoc)
	}
	if msg, _ := errDoc["error"].(string); strings.TrimSpace(msg) == "" {
		t.Fatalf("error_envelope carried empty error: %v", errDoc)
	}

	// Verify serve framing handshake mismatch is rejected with structured error by the live binary.
	t.Run("serve_handshake_version_mismatch", func(t *testing.T) {
		cmd := exec.Command(bin, "--db", db, "serve")
		cmd.Stdin = strings.NewReader("dcstore-serve/v99\n")
		out, err := cmd.Output()
		if err == nil {
			t.Fatalf("expected non-zero exit for dcstore-serve/v99, got stdout %q", out)
		}
		r := bufio.NewReader(bytes.NewReader(out))
		status, err := readHeader(r)
		if err != nil || status != "err" {
			t.Fatalf("expected framed err status, got %q (err %v)", status, err)
		}
		lenLine, err := readHeader(r)
		if err != nil {
			t.Fatalf("reading length header: %v", err)
		}
		n, err := strconv.Atoi(strings.TrimSpace(lenLine))
		if err != nil {
			t.Fatalf("invalid length header %q: %v", lenLine, err)
		}
		body := make([]byte, n)
		if _, err := io.ReadFull(r, body); err != nil {
			t.Fatalf("reading body: %v", err)
		}
		var reply struct {
			OK    bool   `json:"ok"`
			Code  string `json:"code"`
			Error string `json:"error"`
		}
		if err := json.Unmarshal(body, &reply); err != nil {
			t.Fatalf("invalid JSON error body %q: %v", body, err)
		}
		if reply.OK || reply.Code != "unsupported_protocol_version" || reply.Error == "" {
			t.Fatalf("unexpected mismatch reply: %+v", reply)
		}
	})

	// Verify pre-handshake unhandshaked serve client still works against the live binary.
	t.Run("serve_pre_handshake_client_compat", func(t *testing.T) {
		cmd := exec.Command(bin, "--db", db, "serve")
		var req bytes.Buffer
		_ = writeRequest(&req, []string{"health"})
		cmd.Stdin = &req
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("unhandshaked serve client failed: %v (out %q)", err, out)
		}
		r := bufio.NewReader(bytes.NewReader(out))
		status, err := readHeader(r)
		if err != nil || status != "ok" {
			t.Fatalf("expected framed ok status, got %q (err %v)", status, err)
		}
	})

	for name := range contract {
		if !replayed[name] {
			t.Errorf("protocols/dcstore/stdio.v1.json defines %q, but TestTheLiveDCStoreStdioContractReplay did not replay it", name)
		}
	}
}
