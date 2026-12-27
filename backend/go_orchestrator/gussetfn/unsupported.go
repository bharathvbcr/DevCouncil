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

// Close has nothing to release in this build.
func Close() error { return nil }

// Shutdown has nothing to release in this build.
func Shutdown(time.Duration) error { return nil }

// DrainLogs has nothing to drain in this build.
func DrainLogs(io.Writer) (int, error) { return 0, nil }
