package bedrock

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"hash/crc32"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/Manvi/manvi/llm"
	"github.com/bharathvbcr/Manvi/manvi/llm/budget"
)

func encodeTestEventStreamFrame(t *testing.T, eventPayload []byte) []byte {
	t.Helper()
	wrapper, err := json.Marshal(map[string]string{
		"bytes": base64.StdEncoding.EncodeToString(eventPayload),
	})
	if err != nil {
		t.Fatal(err)
	}
	totalLen := uint32(12 + len(wrapper) + 4)
	var buf bytes.Buffer
	_ = binary.Write(&buf, binary.BigEndian, totalLen)
	_ = binary.Write(&buf, binary.BigEndian, uint32(0)) // headers length
	preludeCRC := crc32.ChecksumIEEE(buf.Bytes())
	_ = binary.Write(&buf, binary.BigEndian, preludeCRC)
	buf.Write(wrapper)
	msgCRC := crc32.ChecksumIEEE(buf.Bytes())
	_ = binary.Write(&buf, binary.BigEndian, msgCRC)
	return buf.Bytes()
}

func TestBedrockServiceTierFlexAndBatchWithBudgetSettlement(t *testing.T) {
	for _, tier := range []string{TierFlex, TierBatch} {
		t.Run(tier, func(t *testing.T) {
			var gotBody map[string]any
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				raw, err := io.ReadAll(r.Body)
				if err != nil {
					t.Errorf("read request body: %v", err)
				}
				if err := json.Unmarshal(raw, &gotBody); err != nil {
					t.Errorf("decode request body: %v", err)
				}
				w.Header().Set("Content-Type", "application/vnd.amazon.eventstream")
				frames := [][]byte{
					encodeTestEventStreamFrame(t, []byte(`{"type":"message_start","message":{"usage":{"input_tokens":120}}}`)),
					encodeTestEventStreamFrame(t, []byte(`{"type":"content_block_delta","delta":{"type":"text_delta","text":"{\"findings\":[]}"}}`)),
					encodeTestEventStreamFrame(t, []byte(`{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":45}}`)),
					encodeTestEventStreamFrame(t, []byte(`{"type":"message_stop"}`)),
				}
				for _, f := range frames {
					_, _ = w.Write(f)
				}
			}))
			defer srv.Close()

			adapter := New(Config{
				Region:          "us-east-1",
				Endpoint:        srv.URL,
				AccessKeyID:     "AKIAIOSFODNN7EXAMPLE",
				SecretAccessKey: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
				HTTPClient:      srv.Client(),
			}, nil)

			ledgerPath := filepath.Join(t.TempDir(), "budget.json")
			ledger, err := budget.Open(context.Background(), ledgerPath, 5_000_000_000) // $5
			if err != nil {
				t.Fatalf("budget.Open: %v", err)
			}

			metered := &budget.Provider{
				Inner:  adapter,
				Ledger: ledger,
			}

			stream, err := metered.Stream(context.Background(), llm.Request{
				Model:       DefaultModel,
				System:      "You are a code reviewer.",
				Messages:    []llm.Message{{Role: llm.RoleUser, Content: []llm.ContentBlock{llm.TextBlock{Text: "Review diff"}}}},
				MaxTokens:   256,
				NoToolCalls: true,
				ServiceTier: tier,
			})
			if err != nil {
				t.Fatalf("Stream(%s): %v", tier, err)
			}
			var text strings.Builder
			for {
				chunk, err := stream.Next()
				if err == io.EOF {
					break
				}
				if err != nil {
					t.Fatalf("stream.Next: %v", err)
				}
				text.WriteString(chunk.Text)
			}
			resp, err := stream.Response()
			if err != nil {
				t.Fatalf("stream.Response: %v", err)
			}
			if resp.Usage.InputTokens != 120 || resp.Usage.OutputTokens != 45 {
				t.Fatalf("unexpected usage %+v", resp.Usage)
			}
			if err := stream.Close(); err != nil {
				t.Fatalf("stream.Close: %v", err)
			}

			if got, _ := gotBody["service_tier"].(string); got != tier {
				t.Fatalf("service_tier = %q, want %q", got, tier)
			}
			if text.String() != `{"findings":[]}` {
				t.Fatalf("unexpected response text %q", text.String())
			}

			snap, err := ledger.Snapshot(context.Background())
			if err != nil {
				t.Fatalf("ledger.Snapshot: %v", err)
			}
			if snap.Settled != 1 {
				t.Fatalf("settled = %d, want 1", snap.Settled)
			}
			if snap.SpentNanoUSD <= 0 {
				t.Fatalf("spent_nano_usd = %d, want > 0", snap.SpentNanoUSD)
			}
			if len(snap.InFlight) != 0 {
				t.Fatalf("in_flight = %d, want 0 after settlement", len(snap.InFlight))
			}
		})
	}
}

func TestBedrockRejectsInvalidServiceTier(t *testing.T) {
	adapter := New(Config{
		Region:          "us-east-1",
		Endpoint:        "http://127.0.0.1:1",
		AccessKeyID:     "AKIAIOSFODNN7EXAMPLE",
		SecretAccessKey: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
	}, nil)
	_, err := adapter.Stream(context.Background(), llm.Request{
		Model:       DefaultModel,
		Messages:    []llm.Message{{Role: llm.RoleUser, Content: []llm.ContentBlock{llm.TextBlock{Text: "hi"}}}},
		ServiceTier: "realtime-unbudgeted",
	})
	if err == nil || !strings.Contains(err.Error(), "unsupported service_tier") {
		t.Fatalf("expected unsupported service_tier error, got %v", err)
	}
}

func TestRejectionUnbilled(t *testing.T) {
	adapter := New(Config{Region: "us-east-1"}, nil)
	var rejector budget.UnbilledRejector = adapter

	for _, status := range []int{400, 401, 402, 403, 404, 413, 429, 503} {
		if !rejector.RejectionUnbilled(status) {
			t.Errorf("RejectionUnbilled(%d) = false, want true", status)
		}
	}
	for _, status := range []int{500, 502, 504} {
		if rejector.RejectionUnbilled(status) {
			t.Errorf("RejectionUnbilled(%d) = true, want false", status)
		}
	}
}

func TestBedrockBudgetProviderRefundsUnbilledRejectionsAndRetains500(t *testing.T) {
	for _, tc := range []struct {
		name             string
		status           int
		wantRefused      int64
		wantRetainedAtts int64
		wantRetainedZero bool
	}{
		{"429_refunded", http.StatusTooManyRequests, 1, 0, true},
		{"503_refunded", http.StatusServiceUnavailable, 1, 0, true},
		{"500_retained", http.StatusInternalServerError, 0, 1, false},
		{"504_retained", http.StatusGatewayTimeout, 0, 1, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(`{"message":"boom"}`))
			}))
			defer srv.Close()

			adapter := New(Config{
				Region:          "us-east-1",
				Endpoint:        srv.URL,
				AccessKeyID:     "AKIAEXAMPLE",
				SecretAccessKey: "secret-example-key",
				HTTPClient:      srv.Client(),
			}, nil)
			adapter.client.Retry = transport.RetryPolicy{MaxAttempts: 1}

			ledger, err := budget.Open(context.Background(), t.TempDir()+"/ledger.json", 5_000_000_000)
			if err != nil {
				t.Fatalf("budget.Open: %v", err)
			}
			metered := &budget.Provider{Inner: adapter, Ledger: ledger}
			_, err = metered.Stream(context.Background(), llm.Request{
				Model:     DefaultModel,
				MaxTokens: 128,
				Messages: []llm.Message{
					{Role: llm.RoleUser, Content: []llm.ContentBlock{llm.TextBlock{Text: "hi"}}},
				},
			})
			if err == nil {
				t.Fatal("expected Stream to fail")
			}

			snap, err := ledger.Snapshot(context.Background())
			if err != nil {
				t.Fatalf("Snapshot: %v", err)
			}
			if snap.RefusedAttempts != tc.wantRefused {
				t.Fatalf("RefusedAttempts = %d, want %d", snap.RefusedAttempts, tc.wantRefused)
			}
			if snap.RetainedAttempts != tc.wantRetainedAtts {
				t.Fatalf("RetainedAttempts = %d, want %d", snap.RetainedAttempts, tc.wantRetainedAtts)
			}
			if tc.wantRetainedZero && snap.RetainedNanoUSD != 0 {
				t.Fatalf("RetainedNanoUSD = %d, want 0", snap.RetainedNanoUSD)
			}
			if !tc.wantRetainedZero && snap.RetainedNanoUSD <= 0 {
				t.Fatalf("RetainedNanoUSD = %d, want > 0", snap.RetainedNanoUSD)
			}
		})
	}
}

func TestEventStreamUsageSoFarAndMidStreamPartialBound(t *testing.T) {
	// Before message_start arrives, UsageSoFar must report ok=false.
	s := &eventStream{toolCalls: map[int]*pendingToolCall{}}
	if _, ok := s.UsageSoFar(); ok {
		t.Fatal("UsageSoFar before message_start = true, want false")
	}

	// Stream that emits message_start with cached prompt tokens and one text
	// delta, then hangs until cancelled so we can verify partialBound retention.
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/vnd.amazon.eventstream")
		events := []string{
			`{"type":"message_start","message":{"usage":{"input_tokens":50,"cache_read_input_tokens":900,"cache_creation_input_tokens":150,"output_tokens":0}}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`,
		}
		for _, ev := range events {
			env, _ := json.Marshal(map[string]string{
				"bytes": base64.StdEncoding.EncodeToString([]byte(ev)),
			})
			_, _ = w.Write(encodeEventStreamFrame(env))
		}
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		<-r.Context().Done()
	}))
	defer srv.Close()

	adapter := New(Config{
		Region:          "us-east-1",
		Endpoint:        srv.URL,
		AccessKeyID:     "AKIAEXAMPLE",
		SecretAccessKey: "secret-example-key",
		HTTPClient:      srv.Client(),
	}, nil)

	ledger, err := budget.Open(context.Background(), t.TempDir()+"/ledger.json", 5_000_000_000)
	if err != nil {
		t.Fatalf("budget.Open: %v", err)
	}
	metered := &budget.Provider{Inner: adapter, Ledger: ledger}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	const maxTokens = 100
	stream, err := metered.Stream(ctx, llm.Request{
		Model:     "us.anthropic.claude-3-7-sonnet-20250219-v1:0",
		MaxTokens: maxTokens,
		Messages: []llm.Message{
			{Role: llm.RoleUser, Content: []llm.ContentBlock{llm.TextBlock{Text: "hi"}}},
		},
	})
	if err != nil {
		t.Fatalf("Stream failed: %v", err)
	}
	// Read first text chunk, which means message_start has been processed.
	ch, err := stream.Next()
	if err != nil || ch.Kind != llm.ChunkText || ch.Text != "partial" {
		t.Fatalf("Next = (%+v, %v), want text chunk 'partial'", ch, err)
	}

	reporter, ok := stream.(budget.UsageReporter)
	if !ok {
		t.Fatalf("stream %T does not implement budget.UsageReporter", stream)
	}
	partial, ok := reporter.UsageSoFar()
	if !ok {
		t.Fatal("UsageSoFar after message_start = false, want true")
	}
	if partial.InputTokens != 1100 || partial.CacheReadTokens != 900 || partial.CacheWriteTokens != 150 {
		t.Fatalf("UsageSoFar = %+v, want InputTokens=1100 CacheRead=900 CacheWrite=150", partial)
	}

	cancel()
	_ = stream.Close()

	p, _ := adapter.PriceOf("us.anthropic.claude-3-7-sonnet-20250219-v1:0")
	wantBound, err := p.Bound(partial, maxTokens)
	if err != nil {
		t.Fatalf("Prices.Bound: %v", err)
	}
	snap, err := ledger.Snapshot(context.Background())
	if err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	if snap.RetainedAttempts != 1 || snap.RetainedNanoUSD != wantBound {
		t.Fatalf("Retained = (%d attempts, %d nanoUSD), want (1, %d)", snap.RetainedAttempts, snap.RetainedNanoUSD, wantBound)
	}
}
