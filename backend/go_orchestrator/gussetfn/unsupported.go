//go:build !unix || !cgo

package gussetfn

import (
	"context"
	"io"
	"time"
)

// Match reports ErrUnsupported: there is no engine in this build.
func Match(ctx context.Context, pattern, name string) (bool, error) { return false, ErrUnsupported }

// MatchAny reports ErrUnsupported: there is no engine in this build.
func MatchAny(ctx context.Context, patterns []string, name string) (bool, error) {
	return false, ErrUnsupported
}

// MatchFold reports ErrUnsupported: there is no engine in this build.
func MatchFold(ctx context.Context, pattern, name string) (bool, error) { return false, ErrUnsupported }

// MatchAnyFold reports ErrUnsupported: there is no engine in this build.
func MatchAnyFold(ctx context.Context, patterns []string, name string) (bool, error) {
	return false, ErrUnsupported
}

// Check reports ErrUnsupported: there is no engine in this build.
func Check(ctx context.Context) error { return ErrUnsupported }

// SelfTest reports ErrUnsupported: there is no engine in this build.
func SelfTest(ctx context.Context) error { return ErrUnsupported }

// EvaluateFloor reports ErrUnsupported and a confirm verdict: without the
// engine nothing is allowed.
func EvaluateFloor(ctx context.Context, req FloorRequest) (FloorVerdict, error) {
	return failClosed(), ErrUnsupported
}

// ValidateRiskThreshold reports ErrUnsupported: there is no engine in this build.
func ValidateRiskThreshold(ctx context.Context, threshold float64) error { return ErrUnsupported }

// RedactAuthorization reports ErrUnsupported and RedactedValue, never the input.
func RedactAuthorization(ctx context.Context, headerValue string) (string, error) {
	return RedactedValue, ErrUnsupported
}

// FloorSelfTestPanic reports ErrUnsupported: there is no engine in this build.
func FloorSelfTestPanic(ctx context.Context) error { return ErrUnsupported }

// CheckPolicyGate reports ErrUnsupported: there is no engine in this build.
func CheckPolicyGate(ctx context.Context) error { return ErrUnsupported }

// Close has nothing to release in this build.
func Close() error { return nil }

// Shutdown has nothing to release in this build.
func Shutdown(time.Duration) error { return nil }

// DrainLogs has nothing to drain in this build.
func DrainLogs(io.Writer) (int, error) { return 0, nil }
