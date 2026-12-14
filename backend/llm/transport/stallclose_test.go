package transport_test

import (
	"errors"
	"io"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/llm/transport"
	"github.com/bharathvbcr/DevCouncil/backend/llm/transport/transporttest"
)

// silentBody never delivers a byte and counts how often it is closed.
type silentBody struct{ closes atomic.Int32 }

func (*silentBody) Read([]byte) (int, error) { return 0, io.ErrNoProgress }
func (b *silentBody) Close() error {
	b.closes.Add(1)
	return nil
}

// TestAStalledStreamReleasesItsBodyOnce. The watchdog and SSE.Close both own
// the body; a stall followed by the caller's deferred Close must release it
// once, because an arbitrary io.ReadCloser need not tolerate a second Close.
func TestAStalledStreamReleasesItsBodyOnce(t *testing.T) {
	body := &silentBody{}
	clock := transporttest.NewClock()
	sse := transport.NewSSEWithLimits(body, "[DONE]", time.Second, time.Second, clock)
	clock.Advance(2 * time.Second)
	if n := body.closes.Load(); n != 1 {
		t.Fatalf("the watchdog closed the body %d times on a stall, want 1", n)
	}
	_ = sse.Close()
	_ = sse.Close()
	if n := body.closes.Load(); n != 1 {
		t.Fatalf("the body was closed %d times after a stall and Close, want exactly 1", n)
	}
}

// TestWatchStallAbandonsASilentBodyAndReleasesItOnce. A non-SSE stream gets
// the same watchdog: silence past the limit ends the read with ErrStalled, and
// the watchdog's close plus the caller's Close release the body once.
func TestWatchStallAbandonsASilentBodyAndReleasesItOnce(t *testing.T) {
	body := &silentBody{}
	clock := transporttest.NewClock()
	watched := transport.WatchStall(body, time.Second, time.Second, clock)
	clock.Advance(2 * time.Second)
	var stalled *transport.ErrStalled
	if _, err := watched.Read(make([]byte, 8)); !errors.As(err, &stalled) || !stalled.BeforeFirstToken {
		t.Fatalf("Read error = %v, want a first-token *ErrStalled", err)
	}
	_ = watched.Close()
	if n := body.closes.Load(); n != 1 {
		t.Fatalf("the body was closed %d times, want exactly 1", n)
	}
}
