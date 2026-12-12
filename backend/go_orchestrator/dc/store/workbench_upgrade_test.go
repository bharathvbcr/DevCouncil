package store

import (
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func sqliteEval(t *testing.T, db, statement string) string {
	t.Helper()
	if _, err := exec.LookPath("sqlite3"); err != nil {
		t.Skip("sqlite3 is not installed: cannot age a profile")
	}
	cmd := exec.CommandContext(t.Context(), "sqlite3", "-batch")
	cmd.Stdin = strings.NewReader(".open '" + strings.ReplaceAll(db, "'", "''") + "'\n" + statement + "\n")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("sqlite3 %q: %v: %s", statement, err, out)
	}
	return strings.TrimSpace(string(out))
}

func profileSchemaVersion(t *testing.T, db string) int {
	t.Helper()
	n, err := strconv.Atoi(sqliteEval(t, db, "SELECT version FROM work_meta WHERE id=1"))
	if err != nil {
		t.Fatal(err)
	}
	return n
}

func agedWorkbenchProfile(t *testing.T) (db string, client *Client, currentSchema int) {
	t.Helper()
	db = filepath.Join(t.TempDir(), "profile.sqlite")
	dcstoreBin := testsupport.DCStore(t)
	client = New(dcstoreBin, db)
	t.Cleanup(client.Close)
	if _, err := client.Workbench(t.Context(), "repositories.put", json.RawMessage(`{"request_id":"r","id":"r","expected_revision":0,"name":"DevCouncil","identity_key":"local:r"}`)); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Workbench(t.Context(), "items.put", json.RawMessage(`{"request_id":"t","id":"t","expected_revision":0,"title":"keep me","repository_ids":["r"],"primary_repository_id":"r"}`)); err != nil {
		t.Fatal(err)
	}
	currentSchema = profileSchemaVersion(t, db)
	if currentSchema <= 11 {
		t.Fatalf("a fresh profile is at schema %d, not past the aged 11", currentSchema)
	}
	client.Close()
	sqliteEval(t, db, "UPDATE work_meta SET version=11 WHERE id=1")
	client = New(dcstoreBin, db)
	t.Cleanup(client.Close)
	return db, client, currentSchema
}

func TestWorkbenchReadOfAnOlderProfileIsTypedRefusalAndLeavesProfileUntouched(t *testing.T) {
	db, client, _ := agedWorkbenchProfile(t)
	for _, tc := range []struct {
		method string
		input  string
	}{
		{"items.list", `{}`},
		{"items.get", `{"id":"t"}`},
	} {
		_, err := client.Workbench(t.Context(), tc.method, json.RawMessage(tc.input))
		var refusal *WorkbenchError
		if !errors.As(err, &refusal) || refusal.Code != "schema_upgrade_required" {
			t.Fatalf("%s on older profile: got %v, want schema_upgrade_required", tc.method, err)
		}
	}
	if got := profileSchemaVersion(t, db); got != 11 {
		t.Fatalf("a read moved the profile to schema %d", got)
	}
	matches, _ := filepath.Glob(db + ".pre-schema-*")
	if len(matches) != 0 {
		t.Fatalf("a refused read took a backup: %v", matches)
	}
}

func TestWorkbenchWriteAndStoreUpgradeMigrateAnOlderProfileAfterBackup(t *testing.T) {
	for _, via := range []string{"write", "explicit"} {
		t.Run(via, func(t *testing.T) {
			db, client, currentSchema := agedWorkbenchProfile(t)
			var err error
			if via == "write" {
				_, err = client.Workbench(t.Context(), "items.put", json.RawMessage(`{"request_id":"e","id":"t","expected_revision":1,"title":"edited","repository_ids":["r"],"primary_repository_id":"r"}`))
			} else {
				_, err = client.Workbench(t.Context(), "store.upgrade", json.RawMessage(`{}`))
			}
			if err != nil {
				t.Fatalf("%s: %v", via, err)
			}
			if got := profileSchemaVersion(t, db); got != currentSchema {
				t.Fatalf("schema after %s = %d, want %d", via, got, currentSchema)
			}
			backup := db + ".pre-schema-11.bak"
			if _, err := os.Stat(backup); err != nil {
				t.Fatalf("no backup before the upgrade: %v", err)
			}
			if got := profileSchemaVersion(t, backup); got != 11 {
				t.Fatalf("backup is at schema %d, want 11", got)
			}
			if title := sqliteEval(t, backup, "SELECT json_extract(body,'$.title') FROM work_items WHERE id='t'"); title != "keep me" {
				t.Fatalf("backup does not hold original task: %q", title)
			}
		})
	}
}
