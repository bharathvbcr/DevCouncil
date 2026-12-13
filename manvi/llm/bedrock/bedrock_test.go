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
