package dcverify

// This file holds the Go side's contract checks for the dcverify binary
// itself — the handshake and the diagnosed-failure rule that every binary in
// the analysis plane answers to, asserted by exec'ing the real thing.
//
// It was written before the client in this package existed, when dcverify was
// the one binary this repository built, installed and documented while holding
// it to nothing: dcstore answered to dc/store and dcgrep to dc/dcgrep, and the
// host's verify plane spawned no verifier at all (TASK-P7-1 /
// GAP-P7-DCVERIFY-UNWIRED). The client landed with that wiring, and these
// assertions are unchanged by it — they are about the boundary, not about the
// caller, and a client that goes away would leave them exactly as necessary.
//
// client_interop_test.go holds the other half: what the client relies on the
// binary to do, checked against the same real binary.

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// These are deliberately about the boundary and not about verification results.
// What dcverify decides — which findings a diff earns, how coverage is scored —
// belongs to the Rust suite, and restating it here would make a second owner for
// assertions that already have one. What is checked here is only what a Go
// caller has to be able to rely on: that a reply is one diagnosed JSON object,
// and that the schema version it advertises is the one this repository's
// protocol document names.

// advertisedSchemaVersion is the number protocols/dcverify/v2.schema.json and
// protocols/evidence/v1.md name for `dcverify health.schema_version=2`.
//
// It is pinned because it is a constant on both sides of a process boundary,
// and the document is the side with no compiler. Raising it in Rust without
// moving the document and the hosts that read it is precisely the drift that is
// invisible from either side alone.
const advertisedSchemaVersion = 2

// advertisedEvidenceSchema is the evidence-bundle schema version the same
// protocol document describes. dcverify reports the set it accepts rather than
// a single number, so this is checked for membership: adding a second accepted
// version is a compatible change, dropping this one is not.
const advertisedEvidenceSchema = 1

// health runs the handshake once and returns the raw reply, having already held
// it to the wire contract every binary in the analysis plane answers.
func health(t *testing.T) []byte {
	t.Helper()
	bin := testsupport.DCVerify(t)
	args := []string{"health"}

	stdout, exit, err := testsupport.RunChild(t, bin, args, "")
	if err != nil {
		t.Fatalf("run dcverify health: %v", err)
	}
	testsupport.AssertOneDiagnosedObject(t, "dcverify", args, stdout, exit)
	if exit != 0 {
		t.Fatalf("dcverify health exited %d; the handshake a caller probes with must "+
			"succeed on a working binary: %s", exit, stdout)
	}
	return stdout
}

// TestTheHealthHandshakeIsOneDiagnosedReply is the positive control. Every
// assertion about a misbehaving invocation below is only meaningful if the
// binary passes the same contract when it is behaving.
func TestTheHealthHandshakeIsOneDiagnosedReply(t *testing.T) {
	stdout := health(t)

	var reply struct {
		OK       bool   `json:"ok"`
		Verifier string `json:"verifier"`
	}
	if err := json.Unmarshal(stdout, &reply); err != nil {
		t.Fatalf("decode dcverify health: %v (%q)", err, stdout)
	}
	if !reply.OK {
		t.Fatalf("dcverify health reported ok:false while exiting zero: %s", stdout)
	}
	// The reply says which binary answered. dcstore's health names itself under
	// "store" and this one under "verifier", so a caller that probed the wrong
	// path would otherwise read a healthy reply from the wrong process.
	if reply.Verifier != "dc-verify" {
		t.Errorf("dcverify health names the verifier %q, want %q: %s",
			reply.Verifier, "dc-verify", stdout)
	}
}

// TestTheHealthHandshakeAdvertisesTheDocumentedSchemaVersions holds the binary
// to the numbers protocols/evidence/v1.md publishes. A host decides whether it
// can speak to this verifier by reading them, so they are an interface, not an
// implementation detail.
func TestTheHealthHandshakeAdvertisesTheDocumentedSchemaVersions(t *testing.T) {
	stdout := health(t)

	// Pointers, so that an absent key is distinguishable from a zero. A version
	// field that silently decodes to 0 would read as "older than anything" and
	// send a caller down a compatibility path nobody chose.
	var reply struct {
		SchemaVersion          *int  `json:"schema_version"`
		EvidenceSchemaVersions []int `json:"evidence_schema_versions"`
	}
	if err := json.Unmarshal(stdout, &reply); err != nil {
		t.Fatalf("decode dcverify health: %v (%q)", err, stdout)
	}

	if reply.SchemaVersion == nil {
		t.Fatalf("dcverify health carries no schema_version; protocols/evidence/v1.md "+
			"tells hosts to read one: %s", stdout)
	}
	if *reply.SchemaVersion != advertisedSchemaVersion {
		t.Errorf("dcverify health advertises schema_version %d, but "+
			"protocols/evidence/v1.md names %d; move the document and the hosts that "+
			"read it in the same change, or this number means nothing",
			*reply.SchemaVersion, advertisedSchemaVersion)
	}

	if len(reply.EvidenceSchemaVersions) == 0 {
		t.Fatalf("dcverify health accepts no evidence schema versions; the evidence "+
			"protocol is advertised through this field: %s", stdout)
	}
	if !slices.Contains(reply.EvidenceSchemaVersions, advertisedEvidenceSchema) {
		t.Errorf("dcverify health accepts evidence schemas %v, which does not include "+
			"the documented %d; a bundle written to protocols/evidence/v1.md would be "+
			"refused", reply.EvidenceSchemaVersions, advertisedEvidenceSchema)
	}
}

// TestABadInvocationIsDiagnosedRatherThanSilent is the adversarial half. An
// exit code with no diagnosis in the reply leaves a Go caller reporting
// "failed: exit status 2" and nothing an operator can act on, which is the
// failure AssertOneDiagnosedObject exists to name.
func TestABadInvocationIsDiagnosedRatherThanSilent(t *testing.T) {
	bin := testsupport.DCVerify(t)

	for _, tc := range []struct {
		name string
		args []string
	}{
		{name: "unknown subcommand", args: []string{"no-such-subcommand"}},
		{name: "unknown flag", args: []string{"check", "--no-such-flag"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			stdout, exit, err := testsupport.RunChild(t, bin, tc.args, "")
			if err != nil {
				t.Fatalf("run dcverify %v: %v", tc.args, err)
			}
			if exit == 0 {
				t.Fatalf("dcverify %v exited zero; an invocation it cannot carry out must "+
					"not report success: %s", tc.args, stdout)
			}
			// The contract does the rest: one JSON object, an "ok" field, and a
			// non-zero exit that carries its own reason.
			testsupport.AssertOneDiagnosedObject(t, "dcverify", tc.args, stdout, exit)
		})
	}
}

// evidenceFixturesV1Dir resolves rust/dc-evidence/fixtures/v1 as a canonical
// path (dcverify evidence-check refuses symlinked input components).
func evidenceFixturesV1Dir(t *testing.T) string {
	t.Helper()
	rel := filepath.Join("..", "..", "..", "..", "rust", "dc-evidence", "fixtures", "v1")
	abs, err := filepath.Abs(rel)
	if err != nil {
		t.Fatalf("resolve fixtures dir: %v", err)
	}
	canon, err := filepath.EvalSymlinks(abs)
	if err != nil {
		t.Fatalf("canonicalize fixtures dir %s: %v", abs, err)
	}
	return canon
}

type fixtureExpected struct {
	RunID            string `json:"run_id"`
	SessionID        string `json:"session_id"`
	Epoch            uint64 `json:"epoch"`
	ContractSHA256   string `json:"contract_sha256"`
	CapabilitySHA256 string `json:"capability_sha256"`
}

func loadFixtureExpected(t *testing.T, fixturesDir string) fixtureExpected {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join(fixturesDir, "expected.json"))
	if err != nil {
		t.Fatalf("read expected.json: %v", err)
	}
	var exp fixtureExpected
	if err := json.Unmarshal(raw, &exp); err != nil {
		t.Fatalf("decode expected.json: %v", err)
	}
	return exp
}

// TestEvidenceCheckInterop exercises Client.EvidenceCheck against the real
// dcverify binary using rust/dc-evidence/fixtures/v1/ for passed, failed,
// incomplete, and malformed exit-2 responses.
func TestEvidenceCheckInterop(t *testing.T) {
	fixturesDir := evidenceFixturesV1Dir(t)
	exp := loadFixtureExpected(t, fixturesDir)
	c := New(testsupport.DCVerify(t), fixturesDir)

	t.Run("passed", func(t *testing.T) {
		contractPath := filepath.Join(fixturesDir, "contract.json")
		rawHash, err := FileSHA256Hex(contractPath)
		if err != nil {
			t.Fatalf("FileSHA256Hex(contract.json): %v", err)
		}
		if rawHash != exp.ContractSHA256 {
			t.Fatalf("raw contract sha256 = %s, want %s", rawHash, exp.ContractSHA256)
		}

		rep, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{
			Contract:                 contractPath,
			Bundle:                   filepath.Join(fixturesDir, "bundle.json"),
			ArtifactsRoot:            fixturesDir,
			ExpectedContractSHA256:   rawHash,
			ExpectedCapabilitySHA256: exp.CapabilitySHA256,
			ExpectedRunID:            exp.RunID,
			ExpectedSessionID:        exp.SessionID,
			ExpectedEpoch:            exp.Epoch,
		})
		if err != nil {
			t.Fatalf("EvidenceCheck(passed): %v", err)
		}
		if rep.Verdict != EvidenceVerdictPassed {
			t.Fatalf("verdict = %q, want %q (issues=%+v criteria=%+v)", rep.Verdict, EvidenceVerdictPassed, rep.Issues, rep.Criteria)
		}
		if rep.EvidenceSchemaVersion == nil || *rep.EvidenceSchemaVersion != EvidenceSchemaVersion {
			t.Errorf("evidence_schema_version = %v, want %d", rep.EvidenceSchemaVersion, EvidenceSchemaVersion)
		}
		if rep.ContractSHA256 != rawHash {
			t.Errorf("contract_sha256 = %q, want %q", rep.ContractSHA256, rawHash)
		}
		if rep.RunID != exp.RunID {
			t.Errorf("run_id = %q, want %q", rep.RunID, exp.RunID)
		}
		if len(rep.Criteria) != 1 || rep.Criteria[0].ID != "note-content" || rep.Criteria[0].Verdict != EvidenceVerdictPassed {
			t.Errorf("criteria = %+v, want single passed note-content", rep.Criteria)
		}
		if len(rep.Issues) != 0 {
			t.Errorf("issues = %+v, want empty", rep.Issues)
		}
	})

	t.Run("failed", func(t *testing.T) {
		contractPath := filepath.Join(fixturesDir, "differential-contract.json")
		contractHash, err := FileSHA256Hex(contractPath)
		if err != nil {
			t.Fatalf("FileSHA256Hex(differential-contract.json): %v", err)
		}
		rep, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{
			Contract:                 contractPath,
			Bundle:                   filepath.Join(fixturesDir, "differential-bundle-mismatch.json"),
			ArtifactsRoot:            fixturesDir,
			ExpectedContractSHA256:   contractHash,
			ExpectedCapabilitySHA256: exp.CapabilitySHA256,
			ExpectedRunID:            "run-diff-1",
			ExpectedSessionID:        "ci-1",
			ExpectedEpoch:            1,
		})
		if err != nil {
			t.Fatalf("EvidenceCheck(failed) returned error instead of evaluated failed verdict: %v", err)
		}
		if rep.Verdict != EvidenceVerdictFailed {
			t.Fatalf("verdict = %q, want %q (criteria=%+v issues=%+v)", rep.Verdict, EvidenceVerdictFailed, rep.Criteria, rep.Issues)
		}
		hasFailedCriterion := false
		for _, cr := range rep.Criteria {
			if cr.Verdict == EvidenceVerdictFailed {
				hasFailedCriterion = true
			}
		}
		if !hasFailedCriterion {
			t.Errorf("expected at least one failed criterion, got %+v", rep.Criteria)
		}
	})

	t.Run("incomplete", func(t *testing.T) {
		tmpDir, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatalf("EvalSymlinks(TempDir): %v", err)
		}
		bundleBytes, err := os.ReadFile(filepath.Join(fixturesDir, "bundle.json"))
		if err != nil {
			t.Fatalf("read bundle.json: %v", err)
		}
		incompleteBytes := strings.Replace(string(bundleBytes), `"journal_complete": true`, `"journal_complete": false`, 1)
		if incompleteBytes == string(bundleBytes) {
			t.Fatal("failed to toggle journal_complete in bundle fixture")
		}
		incompletePath := filepath.Join(tmpDir, "bundle-incomplete.json")
		if err := os.WriteFile(incompletePath, []byte(incompleteBytes), 0o600); err != nil {
			t.Fatalf("write incomplete bundle: %v", err)
		}

		rep, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{
			Contract:                 filepath.Join(fixturesDir, "contract.json"),
			Bundle:                   incompletePath,
			ArtifactsRoot:            fixturesDir,
			ExpectedContractSHA256:   exp.ContractSHA256,
			ExpectedCapabilitySHA256: exp.CapabilitySHA256,
			ExpectedRunID:            exp.RunID,
			ExpectedSessionID:        exp.SessionID,
			ExpectedEpoch:            exp.Epoch,
		})
		if err != nil {
			t.Fatalf("EvidenceCheck(incomplete) returned error instead of evaluated incomplete verdict: %v", err)
		}
		if rep.Verdict != EvidenceVerdictIncomplete {
			t.Fatalf("verdict = %q, want %q (issues=%+v)", rep.Verdict, EvidenceVerdictIncomplete, rep.Issues)
		}
		if len(rep.Issues) == 0 {
			t.Errorf("expected non-empty issues for incomplete bundle")
		}
	})

	t.Run("malformed_exit_2", func(t *testing.T) {
		tmpDir, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatalf("EvalSymlinks(TempDir): %v", err)
		}
		badContract := filepath.Join(tmpDir, "bad-contract.json")
		if err := os.WriteFile(badContract, []byte(`{"not":"a valid contract"`), 0o600); err != nil {
			t.Fatalf("write bad contract: %v", err)
		}
		rep, err := c.EvidenceCheck(context.Background(), EvidenceCheckRequest{
			Contract:                 badContract,
			Bundle:                   filepath.Join(fixturesDir, "bundle.json"),
			ArtifactsRoot:            fixturesDir,
			ExpectedContractSHA256:   exp.ContractSHA256,
			ExpectedCapabilitySHA256: exp.CapabilitySHA256,
			ExpectedRunID:            exp.RunID,
			ExpectedSessionID:        exp.SessionID,
			ExpectedEpoch:            exp.Epoch,
		})
		if err == nil {
			t.Fatalf("expected error for malformed exit-2 contract, got report: %+v", rep)
		}
		if rep != nil {
			t.Errorf("expected nil report on error, got %+v", rep)
		}
	})
}
