package prgate

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"testing"
	"time"
)

// TestRetryIsSharedWithOtherClients pins what the hosted app relies on: the same
// rules through the exported entry points, with only DisableRetry, Sleep and Now
// set on the client.
func TestRetryIsSharedWithOtherClients(t *testing.T) {
	for _, tc := range []struct {
		name       string
		repeatable bool
		status     int
		err        error
		want       int
	}{
		{"bad gateway, repeatable", true, http.StatusBadGateway, nil, 3},
		{"bad gateway, not repeatable", false, http.StatusBadGateway, nil, 1},
		{"no reply, repeatable", true, 0, TransportError(errors.New("reset")), 3},
		{"no reply, not repeatable", false, 0, TransportError(errors.New("reset")), 1},
		{"failed before sending", true, 0, errors.New("bad URL"), 1},
		{"refused as too many", false, http.StatusTooManyRequests, nil, 3},
	} {
		t.Run(tc.name, func(t *testing.T) {
			client := &GitHubClient{Sleep: func(context.Context, time.Duration) error { return nil }}
			calls := 0
			_, _, status, err := client.Retry(context.Background(), tc.repeatable, func() ([]byte, http.Header, int, error) {
				calls++
				return nil, http.Header{}, tc.status, tc.err
			})
			if calls != tc.want || status != tc.status || !errors.Is(err, tc.err) {
				t.Fatalf("calls=%d status=%d err=%v, want %d calls with the last reply", calls, status, err, tc.want)
			}
		})
	}
	err := NewGitHubAPIError("PATCH check run", 422, []byte(`{"message":"bad tok_123 value"}`), "tok_123")
	if got := err.Error(); !strings.HasPrefix(got, "github PATCH check run failed (HTTP 422): ") || strings.Contains(got, "tok_123") {
		t.Fatalf("error = %q", got)
	}
}
