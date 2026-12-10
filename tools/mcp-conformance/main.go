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

func loadTranscript(path string) (transcript, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return transcript{}, fmt.Errorf("read transcript %q: %w", path, err)
	}
	var tr transcript
	if err := json.Unmarshal(raw, &tr); err != nil {
		return transcript{}, fmt.Errorf("parse transcript %q: %w", path, err)
	}
	if len(tr.Cases) == 0 {
		return transcript{}, fmt.Errorf("transcript %q has no cases", path)
	}
	return tr, nil
}

type readResult struct {
	line []byte
	err  error
}

// exchangeStdio spawns a fresh server process, writes one newline-delimited
// JSON-RPC request frame to its stdin, reads one newline-delimited response
// frame from its stdout, and terminates/reaps the process within timeout.
func exchangeStdio(ctx context.Context, cmdName string, cmdArgs []string, request map[string]any) (map[string]any, string, error) {
	frame, err := json.Marshal(request)
	if err != nil {
		return nil, "", fmt.Errorf("marshal request: %w", err)
	}

	cmd := exec.CommandContext(ctx, cmdName, cmdArgs...)
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, "", fmt.Errorf("stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, "", fmt.Errorf("stdout pipe: %w", err)
	}
	stderrBuf := &cappedBuffer{limit: maxStderrBytes}
	cmd.Stderr = stderrBuf

	if err := cmd.Start(); err != nil {
		return nil, "", fmt.Errorf("start %q: %w", cmdName, err)
	}

	// Ensure the child is always reaped so no zombie processes leak.
	waitDone := make(chan error, 1)
	reap := func() {
		_ = stdin.Close()
		go func() { waitDone <- cmd.Wait() }()
		select {
		case <-waitDone:
		case <-time.After(exitGraceTimeout):
			if cmd.Process != nil {
				_ = cmd.Process.Kill()
			}
			<-waitDone
		}
	}

	// Start reading stdout before writing so a fast responder cannot block on
	// an unread pipe.
	resCh := make(chan readResult, 1)
	go func() {
		sc := bufio.NewScanner(stdout)
		sc.Buffer(make([]byte, 0, 64<<10), maxLineBytes)
		for sc.Scan() {
			text := bytes.TrimSpace(sc.Bytes())
			if len(text) == 0 {
				continue
			}
			cp := make([]byte, len(text))
			copy(cp, text)
			resCh <- readResult{line: cp}
			return
		}
		if err := sc.Err(); err != nil {
			resCh <- readResult{err: err}
			return
		}
		resCh <- readResult{err: io.EOF}
	}()

	writeErrCh := make(chan error, 1)
	go func() {
		_, werr := stdin.Write(append(frame, '\n'))
		writeErrCh <- werr
	}()

	select {
	case werr := <-writeErrCh:
		if werr != nil {
			reap()
			return nil, stderrBuf.String(), fmt.Errorf("write request: %w", werr)
		}
	case <-ctx.Done():
		reap()
		return nil, stderrBuf.String(), fmt.Errorf("timeout writing request: %w", ctx.Err())
	}

	var res readResult
	select {
	case res = <-resCh:
	case <-ctx.Done():
		reap()
		return nil, stderrBuf.String(), fmt.Errorf("timeout waiting for response: %w", ctx.Err())
	}

	reap()

	if res.err != nil {
		return nil, stderrBuf.String(), fmt.Errorf("read response: %w", res.err)
	}

	var resp map[string]any
	if err := json.Unmarshal(res.line, &resp); err != nil {
		return nil, stderrBuf.String(), fmt.Errorf("decode response %q: %w", string(res.line), err)
	}
	return resp, stderrBuf.String(), nil
}

// checkCase validates one decoded response against the transcript case.
func checkCase(c transcriptCase, resp map[string]any) error {
	if c.ErrorCode != nil {
		got, ok := at(resp, "error.code")
		if !ok || got != float64(*c.ErrorCode) {
			return fmt.Errorf("path error.code = %v (present %v), want %d; response %v", got, ok, *c.ErrorCode, resp)
		}
	} else if errVal, failed := resp["error"]; failed && errVal != nil {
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
		if !ok || !reflect.DeepEqual(got, want) {
			return fmt.Errorf("path %s = %v (present %v), want %v; response %v", path, got, ok, want, resp)
		}
	}
	return nil
}

func runTranscript(tr transcript, cmdName string, cmdArgs []string, timeout time.Duration, out io.Writer) error {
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
