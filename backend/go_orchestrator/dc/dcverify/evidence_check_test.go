package dcverify

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestEvidenceCheckInteropPassesRealV1Fixture(t *testing.T) {
	fixturesDir, err := filepath.Abs(filepath.Join("..", "..", "..", "..", "rust", "dc-evidence", "fixtures", "v1"))
	if err != nil {
		t.Fatalf("abs fixturesDir: %v", err)
	}
	expectedRaw, err := os.ReadFile(filepath.Join(fixturesDir, "expected.json"))
	if err != nil {
		t.Fatalf("read expected.json: %v", err)
	}
	var expected struct {
		ContractSHA256   string `json:"contract_sha256"`
		CapabilitySHA256 string `json:"capability_sha256"`
	}
	if err := json.Unmarshal(expectedRaw, &expected); err != nil {
		t.Fatalf("parse expected.json: %v", err)
	}

	c := New(testsupport.DCVerify(t), "")
	c.Timeout = 60 * time.Second
	report, err := c.EvidenceCheck(context.Background(), EvidenceRequest{
		ContractPath:             filepath.Join(fixturesDir, "contract.json"),
		BundlePath:               filepath.Join(fixturesDir, "bundle.json"),
		ArtifactsRoot:            fixturesDir,
		ExpectedContractSHA256:   expected.ContractSHA256,
		ExpectedCapabilitySHA256: expected.CapabilitySHA256,
		ExpectedRunID:            "run-1",
		ExpectedSessionID:        "desktop-1",
		ExpectedEpoch:            1,
	})
	if err != nil {
		t.Fatalf("EvidenceCheck: %v", err)
	}
	if !report.OK || report.Verdict != EvidenceVerdictPassed {
		t.Fatalf("report = %+v, want ok=true verdict=passed", report)
	}
	if report.EvidenceSchemaVersion != EvidenceSchemaVersion {
		t.Fatalf("evidence_schema_version = %d, want %d", report.EvidenceSchemaVersion, EvidenceSchemaVersion)
	}
	if len(report.Criteria) == 0 || report.Criteria[0].Verdict != EvidenceVerdictPassed {
		t.Fatalf("criteria = %+v, want passed", report.Criteria)
	}
}

func TestEvidenceCheckRefusesMissingOrMismatchedSchemaAndUnknownVerdict(t *testing.T) {
	req := EvidenceRequest{
		ContractPath:             "/tmp/c.json",
		BundlePath:               "/tmp/b.json",
		ArtifactsRoot:            "/tmp",
		ExpectedContractSHA256:   "aaaa",
		ExpectedCapabilitySHA256: "bbbb",
		ExpectedRunID:            "run-1",
		ExpectedSessionID:        "sess-1",
		ExpectedEpoch:            1,
	}
	cases := []struct {
		name string
		json string
		want string
	}{
		{
			name: "missing evidence_schema_version",
			json: `{"ok":true,"verdict":"passed","contract_sha256":"a","bundle_sha256":"b","run_id":"run-1","criteria":[],"issues":[]}`,
			want: "no evidence_schema_version",
		},
		{
			name: "wrong evidence_schema_version",
			json: `{"ok":true,"evidence_schema_version":99,"verdict":"passed","contract_sha256":"a","bundle_sha256":"b","run_id":"run-1","criteria":[],"issues":[]}`,
			want: "speaks evidence schema 99",
		},
		{
			name: "unknown verdict",
			json: `{"ok":true,"evidence_schema_version":1,"verdict":"maybe","contract_sha256":"a","bundle_sha256":"b","run_id":"run-1","criteria":[],"issues":[]}`,
			want: "unknown verdict",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := New(reply(t, tc.json), "")
			c.Timeout = 5 * time.Second
			got, err := c.EvidenceCheck(context.Background(), req)
			if err == nil || got != nil {
				t.Fatalf("expected error, got (%+v, %v)", got, err)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("err = %q, want substring %q", err.Error(), tc.want)
			}
		})
	}
}

func TestClientEnvBuilderAndRequestTimeoutOverride(t *testing.T) {
	dump := filepath.Join(t.TempDir(), "env.txt")
	bin := fake(t, "#!/bin/sh\nenv > '"+dump+"'\ncat >/dev/null\necho '"+cleanReply+"'\n")
	c := New(bin, t.TempDir())
	c.Env = func() []string {
		return []string{"CUSTOM_DCVERIFY_TEST=ok", "PATH=/usr/bin:/bin"}
	}
	if _, err := c.Check(context.Background(), Request{Diff: oneFileDiff, Timeout: 5 * time.Second}); err != nil {
		t.Fatalf("Check with Env: %v", err)
	}
	raw, err := os.ReadFile(dump)
	if err != nil {
		t.Fatalf("read env dump: %v", err)
	}
	if !strings.Contains(string(raw), "CUSTOM_DCVERIFY_TEST=ok") {
		t.Fatalf("child env did not receive custom Env(): %s", raw)
	}

	slow := fake(t, "#!/bin/sh\nexec sleep 30\n")
	cSlow := New(slow, t.TempDir())
	cSlow.Timeout = 30 * time.Second
	_, err = cSlow.Check(context.Background(), Request{Diff: oneFileDiff, Timeout: 200 * time.Millisecond})
	if !errors.Is(err, ErrTimedOut) {
		t.Fatalf("Request.Timeout override err = %v, want ErrTimedOut", err)
	}
}
