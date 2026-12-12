// Command mcp-conformance replays an MCP negotiation conformance transcript
// (such as protocols/mcp/negotiation.v1.json) against any MCP server binary
// over real newline-delimited JSON-RPC stdio pipes.
//
// Each case spawns a fresh server process with a per-case timeout so legacy
// Era latching cannot leak between cases and a hung server cannot wedge CI.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"math/big"
	"os"
	"os/exec"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	defaultTimeout   = 5 * time.Second
	maxLineBytes     = 8 << 20 // 8 MiB, matching protocol_test.go
	maxStderrBytes   = 64 << 10
	exitGraceTimeout = 500 * time.Millisecond
)

type transcript struct {
	Contract string           `json:"contract"`
	Cases    []transcriptCase `json:"cases"`
}

type transcriptCase struct {
	Name      string         `json:"name"`
	Request   map[string]any `json:"request"`
	ErrorCode *int           `json:"error_code"`
	Expect    map[string]any `json:"expect"`
}

// cappedBuffer captures at most limit bytes so a noisy child stderr cannot
// exhaust memory.
type cappedBuffer struct {
	mu    sync.Mutex
	buf   bytes.Buffer
	limit int
}

func (b *cappedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	rem := b.limit - b.buf.Len()
	if rem > 0 {
		if len(p) > rem {
			b.buf.Write(p[:rem])
		} else {
			b.buf.Write(p)
		}
	}
	return len(p), nil
}

func (b *cappedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return strings.TrimSpace(b.buf.String())
}

// at walks a dotted path ("result.supportedVersions.0") through decoded JSON.
func at(doc any, path string) (any, bool) {
	cur := doc
	for _, part := range strings.Split(path, ".") {
		switch node := cur.(type) {
		case map[string]any:
			next, ok := node[part]
			if !ok {
				return nil, false
			}
			cur = next
		case []any:
			i, err := strconv.Atoi(part)
			if err != nil || i < 0 || i >= len(node) {
				return nil, false
			}
			cur = node[i]
		default:
			return nil, false
		}
	}
	return cur, true
}

func decodeJSON(raw []byte, dst any) error {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	if err := dec.Decode(dst); err != nil {
		return err
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return fmt.Errorf("unexpected trailing JSON token")
	}
	return nil
}

func validateTranscript(tr transcript) error {
	if len(tr.Cases) == 0 {
		return fmt.Errorf("transcript has no cases")
	}
	for i, c := range tr.Cases {
		label := c.Name
		if label == "" {
			label = fmt.Sprintf("#%d", i+1)
		}
		if len(c.Request) == 0 {
			return fmt.Errorf("case %q has empty request", label)
		}
		if c.ErrorCode == nil && len(c.Expect) == 0 {
			return fmt.Errorf("case %q has neither error_code nor expect assertions", label)
		}
	}
	return nil
}

func loadTranscript(path string) (transcript, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return transcript{}, fmt.Errorf("read transcript %q: %w", path, err)
	}
	var tr transcript
	if err := decodeJSON(raw, &tr); err != nil {
		return transcript{}, fmt.Errorf("parse transcript %q: %w", path, err)
	}
	if err := validateTranscript(tr); err != nil {
		return transcript{}, fmt.Errorf("transcript %q: %w", path, err)
	}
	return tr, nil
}

func isNotification(msg map[string]any) bool {
	if msg["jsonrpc"] != "2.0" {
		return false
	}
	method, ok := msg["method"].(string)
	if !ok || method == "" {
		return false
	}
	if _, hasID := msg["id"]; hasID {
		return false
	}
	if _, hasResult := msg["result"]; hasResult {
		return false
	}
	if _, hasError := msg["error"]; hasError {
		return false
	}
	return true
}

func toBigRat(v any) (*big.Rat, bool) {
	switch n := v.(type) {
	case json.Number:
		r, ok := new(big.Rat).SetString(n.String())
		return r, ok
	case int:
		return new(big.Rat).SetInt64(int64(n)), true
	case int64:
		return new(big.Rat).SetInt64(n), true
	case uint64:
		return new(big.Rat).SetInt(new(big.Int).SetUint64(n)), true
	case float64:
		r := new(big.Rat).SetFloat64(n)
		return r, r != nil
	default:
		return nil, false
	}
}

func asInt64(v any) (int64, bool) {
	switch n := v.(type) {
	case json.Number:
		i, err := n.Int64()
		return i, err == nil
	case int:
		return int64(n), true
	case int64:
		return n, true
	case float64:
		i := int64(n)
		return i, float64(i) == n
	default:
		return 0, false
	}
}

func jsonValuesEqual(a, b any) bool {
	if ra, oka := toBigRat(a); oka {
		rb, okb := toBigRat(b)
		return okb && ra.Cmp(rb) == 0
	}
	if _, okb := toBigRat(b); okb {
		return false
	}
	switch av := a.(type) {
	case map[string]any:
		bv, ok := b.(map[string]any)
		if !ok || len(av) != len(bv) {
			return false
		}
		for k, val := range av {
			bval, exists := bv[k]
			if !exists || !jsonValuesEqual(val, bval) {
				return false
			}
		}
		return true
	case []any:
		bv, ok := b.([]any)
		if !ok || len(av) != len(bv) {
			return false
		}
		for i := range av {
			if !jsonValuesEqual(av[i], bv[i]) {
				return false
			}
		}
		return true
	default:
		return reflect.DeepEqual(a, b)
	}
}

type readResult struct {
	resp map[string]any
	err  error
}

// exchangeStdio spawns a fresh server process, writes one newline-delimited
// JSON-RPC request frame to its stdin, reads the single JSON-RPC response
// frame from its stdout (skipping any valid notifications), and verifies that
// the process exits cleanly within the grace period.
func exchangeStdio(ctx context.Context, cmdName string, cmdArgs []string, request map[string]any) (map[string]any, string, error) {
	if strings.TrimSpace(cmdName) == "" {
		return nil, "", fmt.Errorf("empty server command")
	}
	resolvedCmd, err := exec.LookPath(cmdName)
	if err != nil {
		return nil, "", fmt.Errorf("resolve %q: %w", cmdName, err)
	}

	frame, err := json.Marshal(request)
	if err != nil {
		return nil, "", fmt.Errorf("marshal request: %w", err)
	}

	// #nosec G204 -- mcp-conformance is a CLI test harness whose explicit
	// purpose is spawning the MCP server binary specified by the caller after --.
	cmd := exec.CommandContext(ctx, resolvedCmd, cmdArgs...) // nosemgrep: go.lang.security.audit.dangerous-exec-command
	configureProcessGroup(cmd)
	cmd.WaitDelay = exitGraceTimeout
	cmd.Stdin = bytes.NewReader(append(frame, '\n'))

	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, "", fmt.Errorf("stdout pipe: %w", err)
	}
	stderrBuf := &cappedBuffer{limit: maxStderrBytes}
	cmd.Stderr = stderrBuf

	if err := cmd.Start(); err != nil {
		return nil, "", fmt.Errorf("start %q: %w", cmdName, err)
	}

	// reap always reaps the child and its process group so no zombies or
	// descendants holding inherited pipes can leak or block past timeout.
	reap := func(forceKill bool) error {
		if forceKill {
			_ = killProcessGroup(cmd)
		}
		waitDone := make(chan error, 1)
		go func() { waitDone <- cmd.Wait() }()
		if forceKill {
			return <-waitDone
		}
		select {
		case werr := <-waitDone:
			return werr
		case <-time.After(exitGraceTimeout):
			_ = killProcessGroup(cmd)
			<-waitDone
			return fmt.Errorf("server did not exit within %s after stdin EOF", exitGraceTimeout)
		}
	}

	// Read stdout until EOF so we skip valid notifications and detect
	// unexpected extra response frames.
	resCh := make(chan readResult, 1)
	go func() {
		sc := bufio.NewScanner(stdout)
		sc.Buffer(make([]byte, 0, 64<<10), maxLineBytes)
		var resp map[string]any
		for sc.Scan() {
			text := bytes.TrimSpace(sc.Bytes())
			if len(text) == 0 {
				continue
			}
			var msg map[string]any
			if err := decodeJSON(text, &msg); err != nil {
				resCh <- readResult{err: fmt.Errorf("decode response %q: %w", string(text), err)}
				return
			}
			if msg == nil {
				resCh <- readResult{err: fmt.Errorf("decode response %q: expected JSON object", string(text))}
				return
			}
			if isNotification(msg) {
				continue
			}
			if resp != nil {
				resCh <- readResult{err: fmt.Errorf("unexpected extra response frame %q", string(text))}
				return
			}
			resp = msg
		}
		if err := sc.Err(); err != nil {
			resCh <- readResult{err: fmt.Errorf("read response: %w", err)}
			return
		}
		if resp == nil {
			resCh <- readResult{err: fmt.Errorf("read response: %w", io.EOF)}
			return
		}
		resCh <- readResult{resp: resp}
	}()

	var res readResult
	select {
	case res = <-resCh:
	case <-ctx.Done():
		_ = killProcessGroup(cmd)
		select {
		case <-resCh:
		case <-time.After(exitGraceTimeout):
		}
		_ = reap(true)
		return nil, stderrBuf.String(), fmt.Errorf("timeout waiting for response: %w", ctx.Err())
	}

	if res.err != nil {
		_ = reap(true)
		return nil, stderrBuf.String(), res.err
	}

	if waitErr := reap(false); waitErr != nil {
		return nil, stderrBuf.String(), fmt.Errorf("server shutdown: %w", waitErr)
	}

	return res.resp, stderrBuf.String(), nil
}

// checkCase validates one decoded response against the transcript case.
func checkCase(c transcriptCase, resp map[string]any) error {
	if resp == nil {
		return fmt.Errorf("response is nil")
	}
	if ver, ok := resp["jsonrpc"]; !ok || ver != "2.0" {
		return fmt.Errorf("path jsonrpc = %v (present %v), want 2.0; response %v", ver, ok, resp)
	}
	if reqID, hasReqID := c.Request["id"]; hasReqID {
		respID, hasRespID := resp["id"]
		if !hasRespID || !jsonValuesEqual(respID, reqID) {
			return fmt.Errorf("path id = %v (present %v), want %v; response %v", respID, hasRespID, reqID, resp)
		}
	}

	if c.ErrorCode != nil {
		if resVal, hasResult := resp["result"]; hasResult {
			return fmt.Errorf("path result: unexpected result %v alongside error; response %v", resVal, resp)
		}
		got, ok := at(resp, "error.code")
		gotInt, isInt := asInt64(got)
		if !ok || !isInt || gotInt != int64(*c.ErrorCode) {
			return fmt.Errorf("path error.code = %v (present %v), want %d; response %v", got, ok, *c.ErrorCode, resp)
		}
	} else if errVal, hasErr := resp["error"]; hasErr {
		return fmt.Errorf("path error: unexpected error %v; response %v", errVal, resp)
	}

	paths := make([]string, 0, len(c.Expect))
	for p := range c.Expect {
		paths = append(paths, p)
	}
	sort.Strings(paths)

	for _, path := range paths {
		want := c.Expect[path]
		got, ok := at(resp, path)
		if !ok || !jsonValuesEqual(got, want) {
			return fmt.Errorf("path %s = %v (present %v), want %v; response %v", path, got, ok, want, resp)
		}
	}
	return nil
}

func runTranscript(tr transcript, cmdName string, cmdArgs []string, timeout time.Duration, out io.Writer) error {
	if err := validateTranscript(tr); err != nil {
		return err
	}
	var failures []string
	for _, c := range tr.Cases {
		ctx, cancel := context.WithTimeout(context.Background(), timeout)
		resp, stderrOut, err := exchangeStdio(ctx, cmdName, cmdArgs, c.Request)
		cancel()
		if err != nil {
			msg := fmt.Sprintf("case %q: %v", c.Name, err)
			if stderrOut != "" {
				msg += fmt.Sprintf(" (stderr: %s)", stderrOut)
			}
			fmt.Fprintf(out, "FAIL: %s\n", msg)
			failures = append(failures, msg)
			continue
		}
		if err := checkCase(c, resp); err != nil {
			msg := fmt.Sprintf("case %q: %v", c.Name, err)
			if stderrOut != "" {
				msg += fmt.Sprintf(" (stderr: %s)", stderrOut)
			}
			fmt.Fprintf(out, "FAIL: %s\n", msg)
			failures = append(failures, msg)
			continue
		}
		fmt.Fprintf(out, "PASS: %s\n", c.Name)
	}

	total := len(tr.Cases)
	failed := len(failures)
	if failed > 0 {
		fmt.Fprintf(out, "FAIL: %d/%d cases failed\n", failed, total)
		return errors.New(strings.Join(failures, "; "))
	}
	fmt.Fprintf(out, "PASS: %d/%d cases passed\n", total, total)
	return nil
}

func runCLI(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("mcp-conformance", flag.ContinueOnError)
	fs.SetOutput(stderr)
	transcriptPath := fs.String("transcript", "", "path to MCP negotiation conformance transcript JSON (required)")
	timeout := fs.Duration("timeout", defaultTimeout, "per-case timeout")
	fs.Usage = func() {
		fmt.Fprintf(stderr, "Usage: mcp-conformance --transcript <path> [--timeout 5s] -- <server-cmd> [args...]\n")
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		return 2
	}
	if *transcriptPath == "" {
		fmt.Fprintln(stderr, "error: --transcript is required")
		fs.Usage()
		return 2
	}
	if *timeout <= 0 {
		fmt.Fprintln(stderr, "error: --timeout must be positive")
		return 2
	}
	cmdArgs := fs.Args()
	if len(cmdArgs) == 0 {
		fmt.Fprintln(stderr, "error: server command is required after --")
		fs.Usage()
		return 2
	}

	tr, err := loadTranscript(*transcriptPath)
	if err != nil {
		fmt.Fprintf(stderr, "error: %v\n", err)
		return 1
	}

	if err := runTranscript(tr, cmdArgs[0], cmdArgs[1:], *timeout, stdout); err != nil {
		return 1
	}
	return 0
}

func main() {
	os.Exit(runCLI(os.Args[1:], os.Stdout, os.Stderr))
}
