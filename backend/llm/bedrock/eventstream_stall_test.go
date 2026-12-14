package bedrock

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/llm"
	"github.com/bharathvbcr/DevCouncil/backend/llm/transport"
	"github.com/bharathvbcr/DevCouncil/backend/llm/transport/transporttest"
)

// stallingStream returns a stream whose server sends headers and frames, then
// holds the connection open and sends nothing more, with the stall watchdog on
// a clock the test drives.
func stallingStream(t *testing.T, clock *transporttest.Clock, frames ...[]byte) llm.Stream {
	t.Helper()
	release := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/vnd.amazon.eventstream")
		w.WriteHeader(http.StatusOK)
		for _, f := range frames {
			_, _ = w.Write(f)
		}
		if fl, ok := w.(http.Flusher); ok {
			fl.Flush()
		}
		select {
		case <-r.Context().Done():
		case <-release:
		}
	}))
	t.Cleanup(srv.Close)
	t.Cleanup(func() { close(release) })
	adapter := New(Config{
		Region:          "us-east-1",
		Endpoint:        srv.URL,
		AccessKeyID:     "AKIAEXAMPLE",
		SecretAccessKey: "secret-example-key",
		HTTPClient:      srv.Client(),
	}, nil)
	adapter.stallClock = clock
	stream, err := adapter.Stream(context.Background(), testRequest())
	if err != nil {
		t.Fatalf("Stream failed: %v", err)
	}
	t.Cleanup(func() { _ = stream.Close() })
	if n := clock.Scheduled(); n != 1 {
		t.Fatalf("the stream scheduled %d timers on the test clock, want 1; the stall watchdog is not armed", n)
	}
	return stream
}

func nextAsync(stream llm.Stream) <-chan error {
	done := make(chan error, 1)
	go func() {
		for {
			if _, err := stream.Next(); err != nil {
				done <- err
				return
			}
		}
	}()
	return done
}

func waitStall(t *testing.T, done <-chan error, wantCold bool) {
	t.Helper()
	select {
	case err := <-done:
		var stalled *transport.ErrStalled
		if !errors.As(err, &stalled) {
			t.Fatalf("Next error = %v, want *transport.ErrStalled", err)
		}
		if stalled.BeforeFirstToken != wantCold {
			t.Fatalf("BeforeFirstToken = %v, want %v", stalled.BeforeFirstToken, wantCold)
		}
	case <-time.After(30 * time.Second):
		t.Fatal("Next stayed blocked on a silent stream after the stall limit passed")
	}
}

func TestEventStreamSilentBeforeFirstFrameIsAbandoned(t *testing.T) {
	clock := transporttest.NewClock()
	stream := stallingStream(t, clock)
	done := nextAsync(stream)
	clock.Advance(transport.FirstTokenBudget(transport.DefaultHostedStallTimeout) + time.Second)
	waitStall(t, done, true)
	if _, err := stream.Response(); err == nil {
		t.Fatal("Response succeeded for a stalled stream")
	}
}

func TestEventStreamSilentAfterOutputIsAbandoned(t *testing.T) {
	clock := transporttest.NewClock()
	stream := stallingStream(t, clock,
		chunkFrame(t, `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`),
	)
	ch, err := stream.Next()
	if err != nil || ch.Text != "partial" {
		t.Fatalf("first Next = %+v, %v", ch, err)
	}
	done := nextAsync(stream)
	clock.Advance(transport.DefaultHostedStallTimeout + time.Second)
	waitStall(t, done, false)
}
