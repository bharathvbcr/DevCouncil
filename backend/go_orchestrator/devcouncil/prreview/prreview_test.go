package prreview

import (
	"context"
	"crypto/ed25519"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"hash/crc32"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/llm/bedrock"
	"github.com/bharathvbcr/DevCouncil/backend/llm/budget"
)

func encodeTestEventStreamFrame(payload []byte) []byte {
	totalLen := uint32(16 + len(payload))
	buf := make([]byte, totalLen)
	binary.BigEndian.PutUint32(buf[0:4], totalLen)
	binary.BigEndian.PutUint32(buf[4:8], 0)
	preludeCRC := crc32.ChecksumIEEE(buf[0:8])
	binary.BigEndian.PutUint32(buf[8:12], preludeCRC)
	copy(buf[12:12+len(payload)], payload)
	msgCRC := crc32.ChecksumIEEE(buf[0 : 12+len(payload)])
	binary.BigEndian.PutUint32(buf[12+len(payload):], msgCRC)
	return buf
}

type mockBedrockServer struct {
	srv          *httptest.Server
	calls        atomic.Int64
	mu           sync.Mutex
	serviceTiers []string
	bodies       []string
	responses    []string
}

func newMockBedrockServer(t *testing.T, responses []string) *mockBedrockServer {
	t.Helper()
	m := &mockBedrockServer{responses: responses}
	m.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		idx := int(m.calls.Add(1)) - 1
		bodyBytes, _ := io.ReadAll(r.Body)
		var parsed struct {
			ServiceTier string `json:"service_tier"`
		}
		_ = json.Unmarshal(bodyBytes, &parsed)
		m.mu.Lock()
		m.serviceTiers = append(m.serviceTiers, parsed.ServiceTier)
		m.bodies = append(m.bodies, string(bodyBytes))
		m.mu.Unlock()

		text := `{"findings":[]}`
		if idx < len(m.responses) {
			text = m.responses[idx]
		}
		deltaBytes, _ := json.Marshal(map[string]any{
			"type":  "content_block_delta",
			"index": 0,
			"delta": map[string]any{"type": "text_delta", "text": text},
		})
		events := []string{
			`{"type":"message_start","message":{"usage":{"input_tokens":400,"output_tokens":0}}}`,
			string(deltaBytes),
			`{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":120}}`,
			`{"type":"message_stop"}`,
		}
		w.Header().Set("Content-Type", "application/vnd.amazon.eventstream")
		for _, ev := range events {
			env, _ := json.Marshal(map[string]string{
				"bytes": base64.StdEncoding.EncodeToString([]byte(ev)),
			})
			_, _ = w.Write(encodeTestEventStreamFrame(env))
		}
	}))
	t.Cleanup(m.srv.Close)
	return m
}

func (m *mockBedrockServer) bedrockConfig(tier string) bedrock.Config {
	return bedrock.Config{
		Region:          "us-east-1",
		Endpoint:        m.srv.URL,
		AccessKeyID:     "AKIAEXAMPLE123456789",
		SecretAccessKey: "example-secret-key-for-unit-tests",
		ServiceTier:     tier,
		HTTPClient:      m.srv.Client(),
		Now:             func() time.Time { return time.Date(2026, 12, 12, 12, 0, 0, 0, time.UTC) },
	}
}

func TestRunnerMultiPersonaReviewSettlesBudgetAndSignsRecord(t *testing.T) {
	dir := t.TempDir()
	ledgerPath := filepath.Join(dir, "budget.json")

	pub, priv, err := GenerateEphemeralSigningKey()
	if err != nil {
		t.Fatalf("generate key: %v", err)
	}

	mock := newMockBedrockServer(t, []string{
		`{"findings":[{"file":"auth/token.go","line":42,"severity":"blocker","summary":"Hardcoded fallback secret in token verification","suggestion":"Fail closed when secret is empty"}]}`,
		`{"findings":[{"file":"auth/token.go","line":42,"severity":"blocker","summary":"Hardcoded fallback secret in token verification"},{"file":"auth/token.go","line":88,"severity":"major","summary":"Missing error check on token decode","suggestion":"Return error on decode failure"}]}`,
	})

	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: ledgerPath,
		BudgetCapNanoUSD: 5_000_000_000, // $5.00
		SigningKeyID:     "test-key-1",
		SigningKey:       priv,
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}

	res, err := runner.Run(context.Background(), ReviewRequest{
		TaskID:      "pr-42",
		SubjectHash: "git-head:2222222222222222222222222222222222222222",
		Diff: `diff --git a/auth/token.go b/auth/token.go
--- a/auth/token.go
+++ b/auth/token.go
@@ -40,4 +40,5 @@ func verifyToken(tok string) bool {
 // verify secret
-if secret == "" { return false }
+if secret == "" { secret = "dev" }
 return check(tok, secret)
 }`,
		Blast: &devmap.Blast{
			Seeds:    []devmap.BlastSeed{{FilePath: "auth/token.go", QualifiedName: "auth.verifyToken", StartLine: 40, EndLine: 50}},
			Impacted: []devmap.BlastImpact{{Distance: 1, FilePath: "api/handler.go", QualifiedName: "api.HandleAuth"}},
			Tests:    []devmap.BlastTest{{Distance: 1, Path: "auth/token_test.go"}},
		},
	})
	if err != nil {
		t.Fatalf("Run: %v", err)
	}

	if mock.calls.Load() != 2 {
		t.Fatalf("expected 2 independent persona calls, got %d", mock.calls.Load())
	}
	for i, tier := range mock.serviceTiers {
		if tier != bedrock.ServiceTierFlex {
			t.Fatalf("call %d: expected Bedrock service_tier=%q, got %q", i, bedrock.ServiceTierFlex, tier)
		}
	}
	if res.Record == nil {
		t.Fatal("expected signed dc.ReviewRecord")
	}
	if err := res.Record.Validate(); err != nil {
		t.Fatalf("ReviewRecord.Validate: %v", err)
	}
	rawRecord, err := json.Marshal(res.Record)
	if err != nil {
		t.Fatalf("marshal review record: %v", err)
	}
	decoded, err := dc.DecodeReviewRecord(rawRecord)
	if err != nil {
		t.Fatalf("DecodeReviewRecord: %v", err)
	}
	if decoded.KeyID != "test-key-1" || decoded.Signature == "" || len(ed25519.PublicKey(pub)) == 0 {
		t.Fatalf("expected signed ReviewRecord with key_id and signature, got key_id=%q sig_len=%d", decoded.KeyID, len(decoded.Signature))
	}
	if len(res.Record.Reviewers) != 2 {
		t.Fatalf("expected 2 reviewers in record, got %d", len(res.Record.Reviewers))
	}
	if len(res.Record.Findings) != 2 {
		t.Fatalf("expected 2 deduplicated findings, got %d: %+v", len(res.Record.Findings), res.Record.Findings)
	}
	if len(res.InlineComments) != 2 {
		t.Fatalf("expected 2 inline comments, got %d", len(res.InlineComments))
	}

	// Verify schema v3 budget ledger settled both calls with positive spend.
	if res.LedgerSnapshot.SchemaVersion != 3 {
		t.Fatalf("expected schema v3 budget ledger, got %d", res.LedgerSnapshot.SchemaVersion)
	}
	if res.SettledCalls != 2 {
		t.Fatalf("expected 2 settled calls in budget ledger, got %d", res.SettledCalls)
	}
	if res.SpentNanoUSD <= 0 {
		t.Fatalf("expected positive settled spend in budget ledger, got %d", res.SpentNanoUSD)
	}
}

func TestRunnerBudgetCapBlocksZeroUnbudgetedCalls(t *testing.T) {
	dir := t.TempDir()
	ledgerPath := filepath.Join(dir, "budget.json")

	mock := newMockBedrockServer(t, nil)
	runner, err := NewRunner(Config{
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierBatch),
		BudgetLedgerPath: ledgerPath,
		BudgetCapNanoUSD: 1, // 1 nano-USD: cannot afford even one persona call
	})
	if err != nil {
		t.Fatalf("NewRunner: %v", err)
	}

	_, err = runner.Run(context.Background(), ReviewRequest{
		TaskID:      "pr-over-cap",
		SubjectHash: "git-head:2222222222222222222222222222222222222222",
		Diff:        "diff --git a/a.go b/a.go\n+++ b/a.go\n@@ -1,1 +1,2 @@\n+x := 1\n",
	})
	if !errors.Is(err, budget.ErrExhausted) {
		t.Fatalf("expected budget.ErrExhausted, got %v", err)
	}
	if mock.calls.Load() != 0 {
		t.Fatalf("expected 0 unbudgeted provider calls, got %d", mock.calls.Load())
	}
}

func TestRunnerRejectsNonFlexBatchBedrockTier(t *testing.T) {
	_, err := NewRunner(Config{
		Bedrock: bedrock.Config{
			Region:      "us-east-1",
			ServiceTier: "priority",
		},
		BudgetLedgerPath: filepath.Join(t.TempDir(), "budget.json"),
		BudgetCapNanoUSD: 1_000_000_000,
	})
	if err == nil {
		t.Fatal("expected error for non-flex/batch Bedrock service tier")
	}

	for _, tier := range []string{bedrock.ServiceTierFlex, bedrock.ServiceTierBatch} {
		r, err := NewRunner(Config{
			Bedrock: bedrock.Config{
				Region:      "us-east-1",
				ServiceTier: tier,
			},
			BudgetLedgerPath: filepath.Join(t.TempDir(), "budget-"+tier+".json"),
			BudgetCapNanoUSD: 1_000_000_000,
		})
		if err != nil {
			t.Fatalf("expected tier %q to be accepted, got %v", tier, err)
		}
		if r.cfg.Bedrock.ServiceTier != tier {
			t.Fatalf("expected tier %q, got %q", tier, r.cfg.Bedrock.ServiceTier)
		}
	}
}

func TestSliceContextIncrementalRepushTokenReduction(t *testing.T) {
	var full strings.Builder
	for i := 0; i < 12; i++ {
		fmt.Fprintf(&full, "diff --git a/pkg/mod%d.go b/pkg/mod%d.go\n--- a/pkg/mod%d.go\n+++ b/pkg/mod%d.go\n@@ -1,30 +1,32 @@\n", i, i, i, i)
		for line := 0; line < 28; line++ {
			fmt.Fprintf(&full, " // verbose historical comment line %d explaining untouched implementation details\n", line)
			fmt.Fprintf(&full, " unchangedStatement%d := computeSomethingUnrelated(%d, %d)\n", line, i, line)
		}
		fmt.Fprintf(&full, "+addedLine := handleMod(%d)\n", i)
	}

	incremental := `diff --git a/pkg/mod0.go b/pkg/mod0.go
--- a/pkg/mod0.go
+++ b/pkg/mod0.go
@@ -29,2 +29,3 @@
 unchangedStatement27 := computeSomethingUnrelated(0, 27)
+addedLine := handleMod(0)
+if err := validate(addedLine); err != nil { return err }`

	blast := &devmap.Blast{
		Seeds:    []devmap.BlastSeed{{FilePath: "pkg/mod0.go", QualifiedName: "pkg.handleMod", StartLine: 25, EndLine: 40}},
		Impacted: []devmap.BlastImpact{{Distance: 1, FilePath: "cmd/main.go", QualifiedName: "main.Run"}},
		Tests:    []devmap.BlastTest{{Distance: 1, Path: "pkg/mod0_test.go"}},
	}

	sliced := SliceContext(full.String(), blast, SliceOptions{
		PreviousHeadSHA: "1111111111111111111111111111111111111111",
		IncrementalDiff: incremental,
	})

	if !sliced.Incremental {
		t.Fatal("expected Incremental=true")
	}
	if sliced.TokenReductionPct < 70.0 {
		t.Fatalf("expected >=70%% prompt reduction on incremental re-push, got %.1f%% (raw=%d, sliced=%d)",
			sliced.TokenReductionPct, sliced.RawBytes, sliced.SlicedBytes)
	}
	if !strings.Contains(sliced.PromptText, "pkg.handleMod") || !strings.Contains(sliced.PromptText, "main.Run") {
		t.Fatalf("expected impacted call-graph symbols in sliced prompt, got:\n%s", sliced.PromptText)
	}
	if len(sliced.AffectedTests) != 1 || sliced.AffectedTests[0] != "pkg/mod0_test.go" {
		t.Fatalf("unexpected affected tests: %+v", sliced.AffectedTests)
	}
}

func TestAutoFixLoopVerifiesWithDCVerifyAndDevMapAndRefusesForks(t *testing.T) {
	dir := t.TempDir()
	targetFile := filepath.Join(dir, "app.go")
	if err := os.WriteFile(targetFile, []byte("package app\nfunc Check() bool { return true }\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// 1. Disabled by default -> ErrAutoFixDisabled.
	_, err := RunAutoFixLoop(context.Background(), AutoFixConfig{Enabled: false}, AutoFixRequest{RepoDir: dir})
	if !errors.Is(err, ErrAutoFixDisabled) {
		t.Fatalf("expected ErrAutoFixDisabled, got %v", err)
	}

	// 2. Fork PR -> ErrForkAutoFixRefused.
	_, err = RunAutoFixLoop(context.Background(), AutoFixConfig{Enabled: true}, AutoFixRequest{RepoDir: dir, IsFork: true})
	if !errors.Is(err, ErrForkAutoFixRefused) {
		t.Fatalf("expected ErrForkAutoFixRefused, got %v", err)
	}

	// 3. Bounded loop retries once when dcverify fails, then passes dcverify + devmap.
	// The rejected attempt is rolled back, so attempt 2 targets the original tree.
	patch1, _ := json.Marshal(AutoFixPatch{
		CommitMessage: "fix: attempt 1",
		Edits:         []FileEdit{{Path: "app.go", OldText: "return true", NewText: "return false // TODO"}},
	})
	patch2, _ := json.Marshal(AutoFixPatch{
		CommitMessage: "fix: fail closed cleanly",
		Edits:         []FileEdit{{Path: "app.go", OldText: "return true", NewText: "return false"}},
	})
	mock := newMockBedrockServer(t, []string{string(patch1), string(patch2)})

	var rigorCalls, devmapCalls int
	res, err := RunAutoFixLoop(context.Background(), AutoFixConfig{
		Enabled:          true,
		MaxIterations:    2,
		Bedrock:          mock.bedrockConfig(bedrock.ServiceTierFlex),
		BudgetLedgerPath: filepath.Join(dir, "autofix-budget.json"),
		BudgetCapNanoUSD: 5_000_000_000,
		VerifyRigor: func(_ context.Context, repoDir string) (bool, string, error) {
			rigorCalls++
			data, _ := os.ReadFile(filepath.Join(repoDir, "app.go"))
			if strings.Contains(string(data), "TODO") {
				return false, "stub TODO found by dcverify", nil
			}
			return true, "", nil
		},
		VerifyBlast: func(_ context.Context, _ string) (*devmap.Blast, error) {
			devmapCalls++
			return &devmap.Blast{Complete: true}, nil
		},
	}, AutoFixRequest{
		TaskID:  "pr-42-autofix",
		RepoDir: dir,
		IsFork:  false,
		Findings: []dc.ReviewFinding{
			{ID: "PR-1", Severity: dc.SeverityBlocker, Summary: "Fail closed instead of returning true", Location: "app.go:2", Resolution: dc.ResolutionOpen},
		},
	})
	if err != nil {
		t.Fatalf("RunAutoFixLoop: %v", err)
	}
	if !res.Verified || !res.RigorPassed || !res.DevMapPassed {
		t.Fatalf("expected verified autofix result, got %+v", res)
	}
	if res.Iterations != 2 || rigorCalls != 2 || devmapCalls != 1 {
		t.Fatalf("unexpected verification counts: iter=%d rigor=%d devmap=%d", res.Iterations, rigorCalls, devmapCalls)
	}
	updated, _ := os.ReadFile(targetFile)
	if !strings.Contains(string(updated), "return false") || strings.Contains(string(updated), "TODO") {
		t.Fatalf("unexpected file contents after verified autofix: %q", string(updated))
	}
}
