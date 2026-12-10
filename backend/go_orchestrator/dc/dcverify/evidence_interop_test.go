package dcverify

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestEvidenceCheckLiveInterop(t *testing.T) {
	fixturesDir, err := filepath.Abs(filepath.Join("..", "..", "..", "..", "rust", "dc-evidence", "fixtures", "v1"))
	if err != nil {
		t.Fatalf("abs fixturesDir: %v", err)
	}
	rawExpected, err := os.ReadFile(filepath.Join(fixturesDir, "expected.json"))
	if err != nil {
		t.Fatalf("read expected.json: %v", err)
	}
	var expected struct {
		ContractSHA256   string `json:"contract_sha256"`
		CapabilitySHA256 string `json:"capability_sha256"`
	}
	if err := json.Unmarshal(rawExpected, &expected); err != nil {
		t.Fatalf("parse expected.json: %v", err)
	}

	c := New(testsupport.DCVerify(t), t.TempDir())
	c.Timeout = 60 * time.Second

	res, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{
		Contract:                 filepath.Join(fixturesDir, "contract.json"),
		Bundle:                   filepath.Join(fixturesDir, "bundle.json"),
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
	if !res.OK {
		t.Fatalf("expected ok=true, got %+v", res)
	}
	if res.EvidenceSchemaVersion == nil || *res.EvidenceSchemaVersion != EvidenceSchemaVersion {
		t.Fatalf("evidence_schema_version = %v, want %d", res.EvidenceSchemaVersion, EvidenceSchemaVersion)
	}
	if res.Verdict != EvidenceVerdictPassed {
		t.Fatalf("verdict = %q, want %q", res.Verdict, EvidenceVerdictPassed)
	}
	if res.RunID != "run-1" {
		t.Fatalf("run_id = %q, want run-1", res.RunID)
	}
	if len(res.Criteria) == 0 || res.Criteria[0].Verdict != EvidenceVerdictPassed {
		t.Fatalf("criteria = %+v, want at least one passed criterion", res.Criteria)
	}
}

func TestEvidenceCheckRejectsInvalidRequestAndUnknownWireFields(t *testing.T) {
	c := New(reply(t, `{"ok":true,"evidence_schema_version":1,"verdict":"passed","contract_sha256":"a","bundle_sha256":"b","run_id":"r","criteria":[],"issues":[],"extra_field":1}`), t.TempDir())
	c.Timeout = 5 * time.Second

	if _, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{}); err == nil || !strings.Contains(err.Error(), "missing contract") {
		t.Fatalf("empty request error = %v, want missing contract", err)
	}

	validReq := EvidenceCheckRequest{
		Contract:                 "c.json",
		Bundle:                   "b.json",
		ArtifactsRoot:            ".",
		ExpectedContractSHA256:   "aaa",
		ExpectedCapabilitySHA256: "bbb",
		ExpectedRunID:            "r",
		ExpectedSessionID:        "s",
		ExpectedEpoch:            1,
	}
	if _, err := c.EvidenceCheck(context.Background(), validReq); err == nil || !strings.Contains(err.Error(), "unknown field") {
		t.Fatalf("unknown field reply error = %v, want unknown field refusal", err)
	}

	wrongVer := New(reply(t, `{"ok":true,"evidence_schema_version":99,"verdict":"passed","contract_sha256":"a","bundle_sha256":"b","run_id":"r","criteria":[],"issues":[]}`), t.TempDir())
	wrongVer.Timeout = 5 * time.Second
	if _, err := wrongVer.EvidenceCheck(context.Background(), validReq); err == nil || !strings.Contains(err.Error(), "speaks schema 99") {
		t.Fatalf("wrong schema version error = %v, want schema mismatch", err)
	}
}
