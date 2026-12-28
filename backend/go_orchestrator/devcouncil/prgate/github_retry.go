package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"
)

const (
	maxRequestAttempts = 3
	// maxRetryBudget bounds the attempts and waits of one call together. A wait
	// that would pass it is not started: GitHub's rate limits can last an hour,
	// and a job that sits waiting is worse than one that says why it failed.
	maxRetryBudget = 20 * time.Second

	maxGitHubErrorMessageRunes = 200
)

// GitHubAPIError is a GitHub response with a failing status.
type GitHubAPIError struct {
	Op      string // e.g. "PATCH issue comment"
	Status  int
	Message string // GitHub's own explanation, bounded and printable; may be empty
}

func (e *GitHubAPIError) Error() string {
	msg := fmt.Sprintf("github %s failed (HTTP %d)", e.Op, e.Status)
	if e.Message != "" {
		msg += ": " + e.Message
	}
	return msg
}

// ErrPermissionRefused matches, with errors.Is, an error in which GitHub says that
// the token may not do this. Trying again with the same token does not help.
var ErrPermissionRefused = errors.New("permission refused")

// Is makes a refusal of the token match ErrPermissionRefused.
func (e *GitHubAPIError) Is(target error) bool {
	return target == ErrPermissionRefused && (e.Status == http.StatusUnauthorized || e.Status == http.StatusForbidden)
}

// GraphQLPermissionRefused reports whether an entry of a GraphQL reply's errors
// refuses the token. The reply itself is an HTTP 200.
func GraphQLPermissionRefused(errType, message string) bool {
	return errType == "FORBIDDEN" || errType == "INSUFFICIENT_SCOPES" ||
		strings.Contains(strings.ToLower(message), "resource not accessible by")
}

// transportError is a request that got no complete reply: GitHub may or may not
// have acted on it.
type transportError struct{ err error }

func (e *transportError) Error() string { return e.err.Error() }
func (e *transportError) Unwrap() error { return e.err }

// TransportError marks err as a request that got no complete reply. Retry reads
// it; a send function passed to Retry must use it for such errors.
func TransportError(err error) error { return &transportError{err} }

func (c *GitHubClient) apiError(op string, status int, raw []byte) error {
	return NewGitHubAPIError(op, status, raw, c.Token)
}

// NewGitHubAPIError describes a failing response with the explanation GitHub
// gave in raw, made safe to log and without token.
func NewGitHubAPIError(op string, status int, raw []byte, token string) *GitHubAPIError {
	return &GitHubAPIError{Op: op, Status: status, Message: gitHubErrorMessage(raw, token)}
}

// gitHubErrorMessage extracts the message GitHub gave, safe to put in a log: one
// line, bounded, and without the token should a proxy have echoed it back.
func gitHubErrorMessage(raw []byte, token string) string {
	var body struct {
		Message string            `json:"message"`
		Errors  []json.RawMessage `json:"errors"`
	}
	if json.Unmarshal(raw, &body) != nil {
		return ""
	}
	msg := body.Message
	// A 422 explains itself only here, for example "Line could not be resolved".
	// Entries are either strings or objects.
	for _, item := range body.Errors {
		var text string
		var object struct {
			Message string `json:"message"`
		}
		if json.Unmarshal(item, &text) != nil && json.Unmarshal(item, &object) == nil {
			text = object.Message
		}
		if strings.TrimSpace(text) != "" {
			msg += " (" + text + ")"
			break
		}
	}
	// Remove the token before cleaning, which could otherwise split it.
	if token = strings.TrimSpace(token); token != "" {
		msg = strings.ReplaceAll(msg, token, "[REDACTED]")
	}
	msg = strings.Map(func(r rune) rune {
		if unicode.IsSpace(r) {
			return ' '
		}
		if !unicode.IsPrint(r) {
			return -1
		}
		return r
	}, msg)
	msg = strings.Join(strings.Fields(msg), " ")
	if utf8.RuneCountInString(msg) > maxGitHubErrorMessageRunes {
		msg = string([]rune(msg)[:maxGitHubErrorMessageRunes]) + "…"
	}
	return msg
}

// doRequest sends a request under the retry rules for its method. GET and PATCH
// give the same end state however often they run. A POST that creates a comment
// or a review does not: after a lost reply it may already have been posted, so
// it is repeated only when GitHub says it was refused.
func (c *GitHubClient) doRequest(ctx context.Context, method, endpoint string, body any) ([]byte, http.Header, int, error) {
	repeatable := method == http.MethodGet || method == http.MethodPatch
	return c.doRequestRetrying(ctx, method, endpoint, body, repeatable)
}

// doIdempotentRequest is doRequest for a POST that is safe to repeat.
func (c *GitHubClient) doIdempotentRequest(ctx context.Context, method, endpoint string, body any) ([]byte, http.Header, int, error) {
	return c.doRequestRetrying(ctx, method, endpoint, body, true)
}

func (c *GitHubClient) doRequestRetrying(ctx context.Context, method, endpoint string, body any, repeatable bool) ([]byte, http.Header, int, error) {
	return c.Retry(ctx, repeatable, func() ([]byte, http.Header, int, error) {
		return c.doRequestOnce(ctx, method, endpoint, body)
	})
}

// Retry calls send until the retry rules say to stop, and returns its last
// reply. It lets another client of the same API share the rules; of c it uses
// only DisableRetry, Sleep and Now. repeatable says that sending the request
// twice leaves GitHub in the same state as sending it once.
func (c *GitHubClient) Retry(ctx context.Context, repeatable bool, send func() ([]byte, http.Header, int, error)) ([]byte, http.Header, int, error) {
	started := c.now()
	for attempt := 1; ; attempt++ {
		raw, headers, status, err := send()
		if c.DisableRetry || attempt >= maxRequestAttempts || ctx.Err() != nil ||
			!shouldRetryRequest(raw, headers, status, err, repeatable) {
			return raw, headers, status, err
		}
		now := c.now()
		wait := retryWait(headers, now, attempt)
		if wait > maxRetryBudget-now.Sub(started) {
			return raw, headers, status, err
		}
		if c.sleep(ctx, wait) != nil {
			return raw, headers, status, err
		}
	}
}

func shouldRetryRequest(raw []byte, headers http.Header, status int, err error, repeatable bool) bool {
	if err != nil {
		// Any other error, such as an empty token, happens before sending and
		// would only happen again.
		var transport *transportError
		return repeatable && errors.As(err, &transport)
	}
	switch status {
	case http.StatusTooManyRequests:
		return true
	case http.StatusForbidden:
		return isRateLimited(raw, headers)
	case http.StatusBadGateway, http.StatusServiceUnavailable, http.StatusGatewayTimeout:
		return repeatable
	}
	return false
}

// isRateLimited tells a rate-limit 403 from a missing permission, which waiting
// cannot fix.
func isRateLimited(raw []byte, headers http.Header) bool {
	if headers.Get("Retry-After") != "" || headers.Get("X-Ratelimit-Remaining") == "0" {
		return true
	}
	return strings.Contains(strings.ToLower(gitHubErrorMessage(raw, "")), "rate limit")
}

// retryWait returns how long to wait before the next attempt: what GitHub asked
// for, or else 1s then 3s. At least one second, as GitHub asks between writes.
func retryWait(headers http.Header, now time.Time, attempt int) time.Duration {
	wait := time.Second
	if attempt > 1 {
		wait = 3 * time.Second
	}
	if after := strings.TrimSpace(headers.Get("Retry-After")); after != "" {
		if secs, err := strconv.ParseInt(after, 10, 32); err == nil {
			wait = time.Duration(secs) * time.Second
		} else if at, err := http.ParseTime(after); err == nil {
			wait = at.Sub(now)
		}
	} else if headers.Get("X-Ratelimit-Remaining") == "0" {
		if epoch, err := strconv.ParseInt(headers.Get("X-Ratelimit-Reset"), 10, 64); err == nil {
			// The reset time is in whole seconds, so allow for the rounding.
			wait = time.Unix(epoch, 0).Add(time.Second).Sub(now)
		}
	}
	return max(wait, time.Second)
}

func (c *GitHubClient) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

func (c *GitHubClient) sleep(ctx context.Context, d time.Duration) error {
	if c.Sleep != nil {
		return c.Sleep(ctx, d)
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}
