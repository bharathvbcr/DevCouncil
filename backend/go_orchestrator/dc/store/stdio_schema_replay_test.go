package store

import (
	"encoding/json"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestDCStoreLiveStdioSchemaReplay(t *testing.T) {
	bin := binary(t)
	schemaPath := filepath.Join("..", "..", "..", "..", "protocols", "dcstore", "stdio.v1.schema.json")
	schema := testsupport.LoadJSONSchema(t, schemaPath)

	db := filepath.Join(t.TempDir(), "state.sqlite")
	c := New(bin, db)
	t.Cleanup(c.Close)
	seedTask(t, c, "TASK-SCHEMA-1")

	runAndValidate := func(label, pointer string, args []string, wantExit int) map[string]any {
		t.Helper()
		stdout, exit, err := testsupport.RunChild(t, bin, args, "")
		if err != nil {
			t.Fatalf("%s: run dcstore %v: %v", label, args, err)
		}
		if wantExit >= 0 && exit != wantExit {
			t.Fatalf("%s: dcstore %v exited %d (want %d): %s", label, args, exit, wantExit, stdout)
		}
		schema.AssertValidPointer(t, label, pointer, stdout)
		var doc map[string]any
		if err := json.Unmarshal(stdout, &doc); err != nil {
			t.Fatalf("%s: unmarshal stdout: %v", label, err)
		}
		return doc
	}

	dbArgs := func(rest ...string) []string {
		return append([]string{"--db", db}, rest...)
	}

	runAndValidate("version", "#/properties/version", []string{"--version"}, 0)
	runAndValidate("health", "#/properties/health", dbArgs("health"), 0)
	runAndValidate("list", "#/properties/list", dbArgs("list"), 0)
	runAndValidate("ready", "#/properties/ready", dbArgs("ready"), 0)
	runAndValidate("task", "#/properties/task", dbArgs("task", "--task", "TASK-SCHEMA-1"), 0)

	acq := runAndValidate("acquire", "#/properties/acquire", dbArgs(
		"acquire", "--task", "TASK-SCHEMA-1", "--owner", "builder-1", "--ttl-seconds", "300",
	), 0)
	leaseObj, _ := acq["lease"].(map[string]any)
	token, _ := leaseObj["token"].(string)
	if token == "" {
		t.Fatalf("acquire returned no lease token: %v", acq)
	}

	runAndValidate("acquire_conflict", "#/properties/acquire_conflict", dbArgs(
		"acquire", "--task", "TASK-SCHEMA-1", "--owner", "builder-2", "--ttl-seconds", "300",
	), 0)
	runAndValidate("diagnose", "#/properties/diagnose", dbArgs(
		"diagnose", "--task", "TASK-SCHEMA-1", "--token", token,
	), 0)
	runAndValidate("renew", "#/properties/renew", dbArgs(
		"renew", "--task", "TASK-SCHEMA-1", "--token", token, "--ttl-seconds", "300",
	), 0)
	runAndValidate("active", "#/properties/active", dbArgs(
		"active", "--task", "TASK-SCHEMA-1",
	), 0)
	runAndValidate("scope_append", "#/properties/scope_append", dbArgs(
		"scope-append", "--task", "TASK-SCHEMA-1", "--token", token,
		"--expected", "[]", "--appended", `["extra.go"]`,
	), 0)
	runAndValidate("evidence_append", "#/properties/evidence_append", dbArgs(
		"evidence-append", "--type", "test", "--task", "TASK-SCHEMA-1", "--data", `{"passed":true}`,
	), 0)
	runAndValidate("evidence_list", "#/properties/evidence_list", dbArgs(
		"evidence-list", "--task", "TASK-SCHEMA-1",
	), 0)
	runAndValidate("review_append", "#/properties/review_append", dbArgs(
		"review-append", "--task", "TASK-SCHEMA-1", "--acceptance-criterion-id", "AC-1",
		"--subject-hash", "git-tree:4b825dc642cb6eb9a060e54bf8d69288fbee4904",
		"--record", `{"schema":1,"passed":true}`,
	), 0)
	runAndValidate("reviews", "#/properties/reviews", dbArgs(
		"reviews", "--task", "TASK-SCHEMA-1",
	), 0)
	runAndValidate("requirements", "#/properties/requirements", dbArgs(
		"requirements", "--task", "TASK-SCHEMA-1",
	), 0)
	runAndValidate("gap_upsert", "#/properties/gap_upsert", dbArgs(
		"gap-upsert", "--id", "GAP-SCHEMA-1", "--severity", "medium", "--gap-type", "coverage",
		"--task", "TASK-SCHEMA-1", "--description", "missing test", "--recommended-fix", "add test",
		"--blocking", "false", "--evidence", `[]`,
	), 0)
	runAndValidate("gaps", "#/properties/gaps", dbArgs("gaps", "--task", "TASK-SCHEMA-1"), 0)
	runAndValidate("gap_history", "#/properties/gap_history", dbArgs("gap-history", "--task", "TASK-SCHEMA-1"), 0)
	runAndValidate("gaps_replace", "#/properties/gaps_replace", dbArgs(
		"gaps-replace", "--task", "TASK-SCHEMA-1", "--wire", encodeVerificationWire(nil, nil),
	), 0)
	runAndValidate("gaps_clear", "#/properties/gaps_clear", dbArgs("gaps-clear", "--task", "TASK-SCHEMA-1"), 0)
	runAndValidate("run_record", "#/properties/run_record", dbArgs(
		"run-record", "--id", "RUN-1", "--task", "TASK-SCHEMA-1", "--sandbox", "local",
		"--environment", `{}`, "--commands", `[]`, "--status", "passed",
		"--started-at", "2026-01-01T00:00:00Z",
	), 0)
	runAndValidate("runs", "#/properties/runs", dbArgs("runs", "--task", "TASK-SCHEMA-1"), 0)
	runAndValidate("run_get", "#/properties/run_get", dbArgs("run-get", "--id", "RUN-1"), 0)
	runAndValidate("handoff", "#/properties/handoff", dbArgs(
		"handoff", "--id", "HO-1", "--task", "TASK-SCHEMA-1", "--from-agent", "builder",
		"--to-agent", "verifier", "--run-id", "RUN-1", "--manifest-path", "/tmp/manifest.json",
		"--status", "pending", "--created-at", "2026-01-01T00:00:00Z",
	), 0)
	runAndValidate("handoff_get", "#/properties/handoff_get", dbArgs("handoff-get", "--id", "HO-1"), 0)
	runAndValidate("release", "#/properties/release", dbArgs(
		"release", "--task", "TASK-SCHEMA-1", "--token", token,
	), 0)
	runAndValidate("error_envelope", "#/properties/error_envelope", dbArgs("not-a-command"), 2)
}
