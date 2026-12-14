package bedrock

import (
	"context"
	"errors"
	"io"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/llm/budget"
)

func TestEventStreamEOFBeforeMessageStopIsAnError(t *testing.T) {
	stream := streamFrames(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}`),
		chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`),
	)
	err := drain(t, stream)
	if errors.Is(err, io.EOF) {
		t.Fatal("Next returned io.EOF for a stream that ended before message_stop")
	}
	if _, again := stream.Next(); again == nil || errors.Is(again, io.EOF) {
		t.Fatalf("second Next = %v, want the same truncation error", again)
	}
	if _, rerr := stream.Response(); rerr == nil {
		t.Fatal("Response succeeded for a stream that ended before message_stop")
	}
}

func TestEventStreamEOFInsideAFrameIsAnError(t *testing.T) {
	full := chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}`)
	// The body ends right after a complete prelude.
	stream := streamFrames(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}`),
		full[:12],
	)
	if err := drain(t, stream); errors.Is(err, io.EOF) {
		t.Fatal("Next returned io.EOF for a body that ended inside a frame")
	}
}

func TestBudgetKeepsReservationForTruncatedBedrockStream(t *testing.T) {
	adapter := frameAdapter(t,
		chunkFrame(t, `{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}`),
		chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`),
	)
	ctx := context.Background()
	ledger, err := budget.Open(ctx, filepath.Join(t.TempDir(), "ledger.json"), 5_000_000_000)
	if err != nil {
		t.Fatalf("budget.Open: %v", err)
	}
	metered := &budget.Provider{Inner: adapter, Ledger: ledger}
	stream, err := metered.Stream(ctx, testRequest())
	if err != nil {
		t.Fatalf("Stream failed: %v", err)
	}
	if err := drain(t, stream); errors.Is(err, io.EOF) {
		t.Fatal("Next returned io.EOF for a stream that ended before message_stop")
	}
	if _, err := stream.Response(); err == nil {
		t.Fatal("Response succeeded for a truncated stream")
	}
	_ = stream.Close()
	snap, err := ledger.Snapshot(ctx)
	if err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	if snap.Settled != 0 || snap.SpentNanoUSD != 0 || snap.RetainedAttempts != 1 || snap.RetainedNanoUSD <= 0 {
		t.Fatalf("ledger = settled %d spent %d retained %d (%d nano-USD); want the reservation retained, nothing settled",
			snap.Settled, snap.SpentNanoUSD, snap.RetainedAttempts, snap.RetainedNanoUSD)
	}
}
