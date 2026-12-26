package devmap

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

type cliStatusOnlyKey struct{}

func withCLIStatus(ctx context.Context) context.Context {
	return context.WithValue(ctx, cliStatusOnlyKey{}, true)
}

func isCLIStatusOnly(ctx context.Context) bool {
	v, _ := ctx.Value(cliStatusOnlyKey{}).(bool)
	return v
}

type warmStatusPreferredKey struct{}

func withWarmStatus(ctx context.Context) context.Context {
	return context.WithValue(ctx, warmStatusPreferredKey{}, true)
}

func isWarmStatusPreferred(ctx context.Context) bool {
	v, _ := ctx.Value(warmStatusPreferredKey{}).(bool)
	return v
}

func (c *Client) hasLiveWarmSession() bool {
	if c == nil {
		return false
	}
	if c.warmShared && c.probeParent != nil {
		return c.probeParent.hasLiveWarmSession()
	}
	c.warmMu.Lock()
	defer c.warmMu.Unlock()
	return c.warm != nil && c.warm.isAlive()
}

// WarmEnabled reports whether warm MCP mode is enabled (and not disabled due
// to an unsupported binary or cancelled owner) on this client or its shared
// warm parent.
func (c *Client) WarmEnabled() bool {
	if c == nil {
		return false
	}
	if c.warmShared && c.probeParent != nil {
		return c.probeParent.WarmEnabled()
	}
	c.warmMu.Lock()
	defer c.warmMu.Unlock()
	if !c.warmEnabled || c.warmDisabled {
		return false
	}
	return c.ownerCtx == nil || c.ownerCtx.Err() == nil
}

var (
	errWarmUnsupported     = errors.New("devmap binary does not speak MCP over stdio")
	errWarmToolUnsupported = errors.New("warm MCP server does not support requested tool or parameters")
)

const (
	warmHandshakeTimeout  = 10 * time.Second
	warmMinMaxFrameBytes  = 16 << 20
	mcpMaxBudget          = 100_000
	mcpMaxTargetBytes     = 4096
	mcpMaxTraversalDepth  = 64
	mcpMaxNeighborTargets = 16
	mcpMaxAccessTargets   = 32
)

// EnableWarmMCP switches this client onto a persistent `devmap mcp` stdio
// session (`P0.3`). Call Close when the client is no longer needed.
//
// The process outlives any single call, so with no owner it lives until Close.
// Prefer EnableWarmMCPContext, which ties it to a caller's lifetime.
func (c *Client) EnableWarmMCP() {
	c.EnableWarmMCPContext(context.Background())
}

// EnableWarmMCPContext is EnableWarmMCP with an owner: the warm `devmap mcp`
// process is a child of ctx, and cancelling ctx closes the session and kills
// the process group. The first live owner is kept; an owner that has already
// been cancelled is replaced, so enabling again after a cancel installs the new
// context. After the owner is cancelled warm calls fall back to the CLI path
// instead of failing; Close still only shuts the current session down and does
// not mark the client unusable.
func (c *Client) EnableWarmMCPContext(ctx context.Context) {
	if ctx == nil {
		ctx = context.Background()
	}
	c.warmMu.Lock()
	c.warmEnabled = true
	register := c.ownerCtx == nil || c.ownerCtx.Err() != nil
	if register {
		c.ownerCtx = ctx
	}
	c.warmMu.Unlock()
	if register && ctx.Done() != nil {
		context.AfterFunc(ctx, func() { _ = c.Close() })
	}
}

// WarmSession returns a client backed by a warm `devmap mcp` stdio session for
// multi-query bursts (such as 25-file `graph_context` fan-out).
//
// If c already has warm MCP enabled, the returned handle shares c's session and
// Close on the returned handle is a no-op (c owns shutdown). Otherwise, the
// returned handle owns a scoped `devmap mcp` process that Close terminates,
// while sharing c's cached capability probe verdict.
func (c *Client) WarmSession() *Client {
	c.warmMu.Lock()
	shared := c.warmEnabled
	c.warmMu.Unlock()

	c.warmMu.Lock()
	owner := c.ownerCtx
	c.warmMu.Unlock()

	child := &Client{
		Binary:       c.Binary,
		Root:         c.Root,
		Timeout:      c.Timeout,
		Budget:       c.Budget,
		maxOutput:    c.maxOutput,
		maxStderr:    c.maxStderr,
		probeTimeout: c.probeTimeout,
		warmEnabled:  true,
		warmShared:   shared,
		probeParent:  c,
		ownerCtx:     owner,
	}
	if !shared && owner != nil && owner.Done() != nil {
		context.AfterFunc(owner, func() { _ = child.Close() })
	}
	return child
}

// Close terminates any warm `devmap mcp` subprocess owned by this client.
func (c *Client) Close() error {
	if c == nil || c.warmShared {
		return nil
	}
	c.closeProbe()
	c.warmMu.Lock()
	sess := c.warm
	c.warm = nil
	c.warmMu.Unlock()
	if sess == nil {
		return nil
	}
	return sess.close()
}

type rpcErrorObj struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
}

func (e *rpcErrorObj) Error() string {
	return fmt.Sprintf("mcp error %d: %s", e.Code, e.Message)
}

type rpcResponse struct {
	result json.RawMessage
	rpcErr *rpcErrorObj
	err    error
}

type mcpSession struct {
	rootCanon  string
	cmd        *exec.Cmd
	procCancel context.CancelFunc
	stdin      io.WriteCloser
	stderr     *proc.CappedBuffer
	maxFrame   int

	writeMu sync.Mutex
	nextID  int64

	toolsMu     sync.Mutex
	toolsLoaded bool
	toolProps   map[string]map[string]bool

	mu       sync.Mutex
	pending  map[int64]chan rpcResponse
	closed   bool
	closeErr error
	done     chan struct{}
	waitDone chan struct{}
	// reaped is set once cmd.Wait has returned: exec's stderr copier has then
	// finished writing to stderr, so the buffer may be read without a race.
	reaped atomic.Bool
}

func startMCPSession(ctx, owner context.Context, binary, root string, env []string, maxOut, maxErr int) (*mcpSession, error) {
	if binary == "" {
		return nil, errors.New("no devmap binary configured")
	}
	if root == "" {
		return nil, errors.New("no repository root configured")
	}
	if maxOut <= 0 {
		maxOut = defaultMaxOutput
	}
	if maxErr <= 0 {
		maxErr = defaultMaxStderr
	}
	maxFrame := max(maxOut, warmMinMaxFrameBytes)

	if owner == nil {
		owner = context.Background()
	}
	procCtx, procCancel := context.WithCancel(owner)
	cmd := exec.CommandContext(procCtx, binary, "--root", root, "mcp")
	proc.ConfigureGroup(cmd)
	cmd.Dir = root
	// This session asks for tools outside the default `core` set, such as
	// devmap_dependencies, and an inherited DEVMAP_MCP_TOOLS must not hide them.
	// Its answers feed gates, which must see the lists the CLI prints rather than
	// the shorter ones cut for a model. An older devmap ignores the variable.
	// A client that restricts its environment restricts this process too.
	if env == nil {
		env = os.Environ()
	}
	cmd.Env = append(append([]string(nil), env...), "DEVMAP_MCP_TOOLS=all", "DEVMAP_MCP_ANSWERS=full")
	cmd.WaitDelay = 500 * time.Millisecond

	stdin, err := cmd.StdinPipe()
	if err != nil {
		procCancel()
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		procCancel()
		return nil, err
	}
	stderr := &proc.CappedBuffer{Limit: maxErr}
	cmd.Stderr = stderr

	startCtx, startCancel := context.WithTimeout(ctx, warmHandshakeTimeout)
	startErr, timedOut := proc.RunBounded(startCtx, cmd.Start)
	startCancel()
	if timedOut {
		_ = stdin.Close()
		procCancel()
		return nil, fmt.Errorf("devmap mcp failed to start within %s", warmHandshakeTimeout)
	}
	if startErr != nil {
		_ = stdin.Close()
		procCancel()
		return nil, startErr
	}

	sess := &mcpSession{
		rootCanon:  canonicalRepoRoot(root),
		cmd:        cmd,
		procCancel: procCancel,
		stdin:      stdin,
		stderr:     stderr,
		maxFrame:   maxFrame,
		nextID:     1,
		pending:    make(map[int64]chan rpcResponse),
		done:       make(chan struct{}),
		waitDone:   make(chan struct{}),
	}

	// One goroutine owns the process's end of life, in this order: read stdout
	// to EOF, reap the child, then fail what is pending. Failing on the bare EOF
	// reported "EOF" before the exit status and stderr were knowable.
	go func() {
		readErr := sess.readLoop(stdout)
		if readErr != nil && !errors.Is(readErr, io.EOF) {
			// A protocol failure while the child may still be running: tell the
			// callers now, then stop the child so Wait cannot block forever.
			sess.failAll(readErr)
			if cmd.Process != nil {
				proc.KillGroupWithEscalation(cmd.Process.Pid, 500*time.Millisecond)
			}
		}
		waitErr := cmd.Wait()
		sess.reaped.Store(true)
		sess.failAll(sess.deathError(waitErr))
		close(sess.waitDone)
	}()

	hsCtx, hsCancel := context.WithTimeout(ctx, warmHandshakeTimeout)
	defer hsCancel()
	if err := sess.handshake(hsCtx); err != nil {
		_ = sess.close()
		if errors.Is(ctx.Err(), context.Canceled) || errors.Is(ctx.Err(), context.DeadlineExceeded) {
			return nil, ctx.Err()
		}
		if tail := sess.stderrTail(); tail != "" {
			return nil, fmt.Errorf("%w: %v (stderr: %s)", errWarmUnsupported, err, tail)
		}
		return nil, fmt.Errorf("%w: %v", errWarmUnsupported, err)
	}
	return sess, nil
}

func (s *mcpSession) handshake(ctx context.Context) error {
	initParams := map[string]any{
		"protocolVersion": "2025-11-25",
		"capabilities":    map[string]any{},
		"clientInfo": map[string]any{
			"name":    "devcouncil-go",
			"version": "0.1.0",
		},
	}
	res, err := s.roundTrip(ctx, "initialize", initParams)
	if err != nil {
		return err
	}
	var parsed struct {
		ProtocolVersion string `json:"protocolVersion"`
	}
	if err := json.Unmarshal(res, &parsed); err != nil || parsed.ProtocolVersion == "" {
		return errors.New("invalid MCP initialize response")
	}
	return s.sendNotification("notifications/initialized", map[string]any{})
}

func (s *mcpSession) sendNotification(method string, params any) error {
	frame, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"method":  method,
		"params":  params,
	})
	if err != nil {
		return err
	}
	frame = append(frame, '\n')
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	_, err = s.stdin.Write(frame)
	return err
}

func (s *mcpSession) roundTrip(ctx context.Context, method string, params any) (json.RawMessage, error) {
	id := atomic.AddInt64(&s.nextID, 1)
	ch := make(chan rpcResponse, 1)

	s.mu.Lock()
	if s.closed {
		err := s.closeErr
		s.mu.Unlock()
		if err == nil {
			err = io.EOF
		}
		return nil, err
	}
	s.pending[id] = ch
	s.mu.Unlock()

	frame, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"id":      id,
		"method":  method,
		"params":  params,
	})
	if err != nil {
		s.removePending(id)
		return nil, err
	}
	frame = append(frame, '\n')

	s.writeMu.Lock()
	_, writeErr := s.stdin.Write(frame)
	s.writeMu.Unlock()
	if writeErr != nil {
		s.removePending(id)
		return nil, writeErr
	}

	select {
	case resp := <-ch:
		if resp.err != nil {
			return nil, resp.err
		}
		if resp.rpcErr != nil {
			return nil, resp.rpcErr
		}
		return resp.result, nil
	case <-s.done:
		s.removePending(id)
		s.mu.Lock()
		err := s.closeErr
		s.mu.Unlock()
		if err == nil {
			err = io.EOF
		}
		return nil, err
	case <-ctx.Done():
		s.removePending(id)
		_ = s.sendNotification("notifications/cancelled", map[string]any{
			"requestId": id,
		})
		return nil, ctx.Err()
	}
}

func (s *mcpSession) removePending(id int64) {
	s.mu.Lock()
	delete(s.pending, id)
	s.mu.Unlock()
}

func (s *mcpSession) failAll(err error) {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	s.closed = true
	if err == nil {
		err = io.EOF
	}
	s.closeErr = err
	pending := s.pending
	s.pending = make(map[int64]chan rpcResponse)
	close(s.done)
	s.mu.Unlock()

	for _, ch := range pending {
		ch <- rpcResponse{err: err}
	}
}

func (s *mcpSession) isAlive() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return !s.closed
}

// readLoop dispatches frames until stdout ends and returns why it ended
// (io.EOF for a plain close). It never fails the session itself for an end of
// stream: the exit status is not known yet.
func (s *mcpSession) readLoop(r io.Reader) error {
	br := bufio.NewReaderSize(r, 64<<10)
	for {
		line, overflowed, err := readBoundedLine(br, s.maxFrame)
		if overflowed {
			return errCapped
		}
		if len(line) > 0 {
			s.dispatchLine(line)
		}
		if err != nil {
			return err
		}
	}
}

// warmStderrTail is how much of the child's stderr an error carries.
const warmStderrTail = 2 << 10

// stderrTail is the last bytes the child wrote to stderr, flattened to one
// printable line, for inclusion in an error. Empty when it wrote nothing.
func (s *mcpSession) stderrTail() string {
	// CappedBuffer is locked, so a read cannot race the writer, but exec's copier
	// writes to it until Wait returns: the tail is read only after the process
	// is reaped so it is the whole of what the child said. A live session
	// reports no tail rather than a partial one.
	if s.stderr == nil || !s.reaped.Load() {
		return ""
	}
	raw := s.stderr.Bytes()
	if len(raw) > warmStderrTail {
		raw = raw[len(raw)-warmStderrTail:]
	}
	text := strings.Map(func(r rune) rune {
		if r == '\n' || r == '\t' {
			return ' '
		}
		if r < 0x20 || r == 0x7f {
			return -1
		}
		return r
	}, string(raw))
	return strings.TrimSpace(text)
}

// deathError is what a session that ended on its own reports: the exit status
// and the stderr tail, wrapping io.EOF when the child exited cleanly.
func (s *mcpSession) deathError(waitErr error) error {
	cause := waitErr
	if cause == nil {
		cause = io.EOF
	}
	if tail := s.stderrTail(); tail != "" {
		return fmt.Errorf("devmap mcp ended: %w (stderr: %s)", cause, tail)
	}
	return fmt.Errorf("devmap mcp ended: %w", cause)
}

func readBoundedLine(br *bufio.Reader, limit int) ([]byte, bool, error) {
	var buf []byte
	for {
		frag, err := br.ReadSlice('\n')
		if len(buf)+len(frag) > limit {
			// Drain until newline or EOF without retaining more bytes.
			for errors.Is(err, bufio.ErrBufferFull) {
				_, err = br.ReadSlice('\n')
			}
			return nil, true, err
		}
		if err == nil {
			if len(buf) == 0 {
				return bytes.TrimSpace(frag), false, nil
			}
			buf = append(buf, frag...)
			return bytes.TrimSpace(buf), false, nil
		}
		if errors.Is(err, bufio.ErrBufferFull) {
			buf = append(buf, frag...)
			continue
		}
		buf = append(buf, frag...)
		return bytes.TrimSpace(buf), false, err
	}
}

func (s *mcpSession) dispatchLine(line []byte) {
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(line, &raw); err != nil {
		// Non-JSON output on stdout violates MCP stdio framing; fail closed.
		s.failAll(fmt.Errorf("unparseable MCP frame: %w", err))
		return
	}

	if methodRaw, hasMethod := raw["method"]; hasMethod {
		if _, hasResult := raw["result"]; !hasResult {
			if _, hasErr := raw["error"]; !hasErr {
				// Server-initiated request or notification.
				if idRaw, hasID := raw["id"]; hasID && len(idRaw) > 0 && string(idRaw) != "null" {
					var method string
					_ = json.Unmarshal(methodRaw, &method)
					if method == "roots/list" {
						s.replyServerRequest(idRaw, map[string]any{"roots": []any{}})
					}
				}
				return
			}
		}
	}

	idRaw, ok := raw["id"]
	if !ok {
		return
	}
	var id int64
	if err := json.Unmarshal(idRaw, &id); err != nil {
		return
	}

	var resp rpcResponse
	if errRaw, hasErr := raw["error"]; hasErr && string(errRaw) != "null" {
		var rpcErr rpcErrorObj
		if err := json.Unmarshal(errRaw, &rpcErr); err != nil {
			resp.err = fmt.Errorf("malformed MCP error object: %w", err)
		} else {
			resp.rpcErr = &rpcErr
		}
	} else {
		resp.result = raw["result"]
	}

	s.mu.Lock()
	ch, waiting := s.pending[id]
	if waiting {
		delete(s.pending, id)
	}
	s.mu.Unlock()
	if waiting {
		ch <- resp
	}
}

func (s *mcpSession) replyServerRequest(id json.RawMessage, result any) {
	frame, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"id":      id,
		"result":  result,
	})
	if err != nil {
		return
	}
	frame = append(frame, '\n')
	s.writeMu.Lock()
	_, _ = s.stdin.Write(frame)
	s.writeMu.Unlock()
}

func (s *mcpSession) close() error {
	s.writeMu.Lock()
	_ = s.stdin.Close()
	s.writeMu.Unlock()

	select {
	case <-s.waitDone:
		s.procCancel()
		return nil
	case <-time.After(250 * time.Millisecond):
	}

	if s.cmd != nil && s.cmd.Process != nil {
		proc.KillGroupWithEscalation(s.cmd.Process.Pid, 500*time.Millisecond)
	}
	s.procCancel()
	select {
	case <-s.waitDone:
	case <-time.After(time.Second):
	}
	return nil
}

func canonicalRepoRoot(p string) string {
	if p == "" {
		return ""
	}
	abs, err := filepath.Abs(p)
	if err != nil {
		abs = filepath.Clean(p)
	}
	if resolved, err := filepath.EvalSymlinks(abs); err == nil {
		return filepath.Clean(resolved)
	}
	return filepath.Clean(abs)
}

func (c *Client) decodeWarmMCP(ctx context.Context, into any, timeout time.Duration, args ...string) (bool, error) {
	return c.decodeWarmMCPWithStdin(ctx, into, timeout, nil, args...)
}

func (c *Client) decodeWarmMCPWithStdin(ctx context.Context, into any, timeout time.Duration, stdin []byte, args ...string) (bool, error) {
	if c.warmShared && c.probeParent != nil {
		return c.probeParent.decodeWarmMCPWithStdin(ctx, into, timeout, stdin, args...)
	}

	c.warmMu.Lock()
	enabled := c.warmEnabled && !c.warmDisabled
	ownerGone := c.ownerCtx != nil && c.ownerCtx.Err() != nil
	c.warmMu.Unlock()
	if !enabled || len(args) == 0 {
		return false, nil
	}
	if ownerGone {
		// The owner's lifetime is over: its session was closed with it. Answer
		// from the CLI rather than failing every call with "context canceled".
		return false, nil
	}

	toolName, toolArgs, ok := c.mapWarmToolArgs(ctx, stdin, args)
	if !ok {
		return false, nil
	}

	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	callCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	for attempt := range 2 {
		sess, err := c.getOrStartWarmSession(callCtx)
		if err != nil {
			if errors.Is(err, errWarmUnsupported) {
				c.warmMu.Lock()
				c.warmDisabled = true
				c.warmMu.Unlock()
				return false, nil
			}
			return true, err
		}

		retry, callErr := c.callWarmTool(callCtx, sess, args[0], toolName, toolArgs, into)
		if callErr == nil {
			return true, nil
		}
		if errors.Is(callErr, errWarmToolUnsupported) {
			return false, nil
		}
		if retry && attempt == 0 {
			c.dropWarmSession(sess)
			continue
		}
		// The call's own deadline expired (the caller's context is intact) and
		// the server never answered: it is hung, not slow. Kill it, so the
		// next call starts a fresh process instead of queueing behind it.
		if ctx.Err() == nil && errors.Is(callCtx.Err(), context.DeadlineExceeded) {
			c.dropWarmSession(sess) // kills the group and waits for the reap
			if tail := sess.stderrTail(); tail != "" {
				callErr = fmt.Errorf("%w (stderr: %s)", callErr, tail)
			}
		}
		return true, callErr
	}
	return false, nil
}

func (c *Client) getOrStartWarmSession(ctx context.Context) (*mcpSession, error) {
	c.warmMu.Lock()
	if c.warmDisabled {
		c.warmMu.Unlock()
		return nil, errWarmUnsupported
	}
	if c.warm != nil && c.warm.isAlive() {
		sess := c.warm
		c.warmMu.Unlock()
		return sess, nil
	}
	old := c.warm
	c.warm = nil
	c.warmMu.Unlock()

	if old != nil {
		_ = old.close()
	}

	// Build and start under warmMu to serialize concurrent first-call callers onto
	// a single `devmap mcp` subprocess.
	c.warmMu.Lock()
	defer c.warmMu.Unlock()
	if c.warmDisabled {
		return nil, errWarmUnsupported
	}
	if c.warm != nil && c.warm.isAlive() {
		return c.warm, nil
	}
	sess, err := startMCPSession(ctx, c.ownerCtx, c.Binary, c.Root, c.Env, c.maxOutput, c.maxStderr)
	if err != nil {
		return nil, err
	}
	c.warm = sess
	return sess, nil
}

func (c *Client) dropWarmSession(target *mcpSession) {
	c.warmMu.Lock()
	var toClose *mcpSession
	if c.warm == target {
		toClose = c.warm
		c.warm = nil
	}
	c.warmMu.Unlock()
	if toClose != nil {
		_ = toClose.close()
	}
}

func (c *Client) mapWarmToolArgs(ctx context.Context, stdin []byte, args []string) (string, map[string]any, bool) {
	switch args[0] {
	case "status":
		if len(args) != 1 || isCLIStatusOnly(ctx) || (!c.hasLiveWarmSession() && !isWarmStatusPreferred(ctx)) {
			return "", nil, false
		}
		return "devmap_status", map[string]any{
			"repo_path": c.Root,
		}, true

	case "search":
		// Expected CLI shape: ["search", "--budget", "<N>", "--", "<query>"]
		if len(args) != 5 || args[1] != "--budget" || args[3] != "--" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget || len(args[4]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		return "devmap_search", map[string]any{
			"repo_path": c.Root,
			"query":     args[4],
			"budget":    budget,
		}, true

	case "deps":
		// Expected CLI shape: ["deps", "--budget", "<N>", "--", "<target>"]
		if len(args) != 5 || args[1] != "--budget" || args[3] != "--" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget || len(args[4]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		return "devmap_dependencies", map[string]any{
			"repo_path": c.Root,
			"target":    args[4],
			"budget":    budget,
		}, true

	case "dead":
		// Expected CLI shape: ["dead", "--budget", "<N>"]
		if len(args) != 3 || args[1] != "--budget" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget {
			return "", nil, false
		}
		return "devmap_dead_symbols", map[string]any{
			"repo_path": c.Root,
			"budget":    budget,
		}, true

	case "explore":
		// Expected CLI shape: ["explore", "--budget", "<N>", "--depth", "<D>", "--min-confidence", "<F>", "--", "<query>"]
		if len(args) != 9 || args[1] != "--budget" || args[3] != "--depth" || args[5] != "--min-confidence" || args[7] != "--" {
			return "", nil, false
		}
		budget, depth, ok := parseWarmBudgetDepth(args[2], args[4])
		if !ok || args[8] == "" || len(args[8]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		minConf, ok := parseWarmConfidence(args[6])
		if !ok {
			return "", nil, false
		}
		return "devmap_explore", map[string]any{
			"repo_path":      c.Root,
			"query":          args[8],
			"budget":         budget,
			"depth":          depth,
			"min_confidence": minConf,
		}, true

	case "impact":
		// Expected CLI shape: ["impact", "--budget", "<N>", "--depth", "<D>", ("--min-rung", "<R>",)? "--", "<target>"]
		if len(args) < 6 || args[1] != "--budget" || args[3] != "--depth" {
			return "", nil, false
		}
		budget, depth, ok := parseWarmBudgetDepth(args[2], args[4])
		if !ok {
			return "", nil, false
		}
		idx := 5
		var minRung string
		if idx+2 < len(args) && args[idx] == "--min-rung" {
			if !validWarmRung(args[idx+1]) {
				return "", nil, false
			}
			minRung = args[idx+1]
			idx += 2
		}
		if idx+2 != len(args) || args[idx] != "--" || args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"target":    args[idx+1],
			"budget":    budget,
			"depth":     depth,
		}
		if minRung != "" {
			toolArgs["min_rung"] = minRung
		}
		return "devmap_impact", toolArgs, true

	case "trace":
		// Expected CLI shape: ["trace", "--budget", "<N>", "--depth", "<D>", ("--min-rung", "<R>",)? "--", "<from>", ("<to>")?]
		if len(args) < 6 || args[1] != "--budget" || args[3] != "--depth" {
			return "", nil, false
		}
		budget, depth, ok := parseWarmBudgetDepth(args[2], args[4])
		if !ok {
			return "", nil, false
		}
		idx := 5
		var minRung string
		if idx+2 < len(args) && args[idx] == "--min-rung" {
			if !validWarmRung(args[idx+1]) {
				return "", nil, false
			}
			minRung = args[idx+1]
			idx += 2
		}
		if idx >= len(args) || args[idx] != "--" {
			return "", nil, false
		}
		endpoints := args[idx+1:]
		if len(endpoints) < 1 || len(endpoints) > 2 || endpoints[0] == "" || len(endpoints[0]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"from":      endpoints[0],
			"budget":    budget,
			"depth":     depth,
		}
		if len(endpoints) == 2 {
			if endpoints[1] == "" || len(endpoints[1]) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["to"] = endpoints[1]
		}
		if minRung != "" {
			toolArgs["min_rung"] = minRung
		}
		return "devmap_trace", toolArgs, true

	case "affected":
		// Expected CLI shape: ["affected", "--budget", "<N>", "--depth", "<D>", "--min-confidence", "<F>", "--", "<t1>", ...]
		if len(args) < 9 || args[1] != "--budget" || args[3] != "--depth" || args[5] != "--min-confidence" || args[7] != "--" {
			return "", nil, false
		}
		budget, depth, ok := parseWarmBudgetDepth(args[2], args[4])
		if !ok {
			return "", nil, false
		}
		minConf, ok := parseWarmConfidence(args[6])
		if !ok {
			return "", nil, false
		}
		targets := args[8:]
		if !validWarmTargets(targets) {
			return "", nil, false
		}
		return "devmap_affected_tests", map[string]any{
			"repo_path":      c.Root,
			"targets":        targets,
			"budget":         budget,
			"depth":          depth,
			"min_confidence": minConf,
		}, true

	case "neighbors":
		// Expected CLI shape: ["neighbors", "--budget", "<N>", "--depth", "<D>", "--", "<t1>", ...]
		if len(args) < 7 || args[1] != "--budget" || args[3] != "--depth" || args[5] != "--" {
			return "", nil, false
		}
		budget, depth, ok := parseWarmBudgetDepth(args[2], args[4])
		if !ok {
			return "", nil, false
		}
		targets := args[6:]
		if !validWarmTargets(targets) {
			return "", nil, false
		}
		return "devmap_neighbors", map[string]any{
			"repo_path": c.Root,
			"targets":   targets,
			"budget":    budget,
			"depth":     depth,
		}, true

	case "ask":
		// Expected CLI shape: ["ask", "--evidence", "--budget", "<N>", ("--min-confidence", "<F>",)? "--", "<query>"]
		if len(args) < 6 || args[1] != "--evidence" || args[2] != "--budget" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[3])
		if err != nil || budget < 1 || budget > mcpMaxBudget {
			return "", nil, false
		}
		idx := 4
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"budget":    budget,
		}
		if idx+2 < len(args) && args[idx] == "--min-confidence" {
			minConf, ok := parseWarmConfidence(args[idx+1])
			if !ok {
				return "", nil, false
			}
			toolArgs["min_confidence"] = minConf
			idx += 2
		}
		if idx+2 != len(args) || args[idx] != "--" || args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs["query"] = args[idx+1]
		return "devmap_ask_evidence", toolArgs, true

	case "blast":
		// Expected CLI shapes:
		//   ["blast", ("--since"|"--at", "<val>"), ("--depth", "<D>")?]
		//   ["blast", ("--since=<val>"|"--at=<val>"), ("--depth", "<D>")?]
		// each with an optional trailing "--max-json-bytes=<N>". The tool has no
		// such argument: it caps the result itself and marks what it cut, and
		// BlastWithDepth re-asks the CLI when it did.
		if last := len(args) - 1; strings.HasPrefix(args[last], maxJSONBytesFlag) {
			args = args[:last]
		}
		toolArgs := map[string]any{"repo_path": c.Root}
		idx := 1
		if idx >= len(args) {
			return "", nil, false
		}
		switch {
		case strings.HasPrefix(args[idx], "--since="):
			val := strings.TrimPrefix(args[idx], "--since=")
			if val == "" || len(val) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["since"] = val
			idx++
		case args[idx] == "--since" && idx+1 < len(args):
			if args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["since"] = args[idx+1]
			idx += 2
		case strings.HasPrefix(args[idx], "--at="):
			val := strings.TrimPrefix(args[idx], "--at=")
			if val == "" || len(val) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["at"] = val
			idx++
		case args[idx] == "--at" && idx+1 < len(args):
			if args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["at"] = args[idx+1]
			idx += 2
		default:
			return "", nil, false
		}
		if idx < len(args) {
			if idx+2 != len(args) || args[idx] != "--depth" {
				return "", nil, false
			}
			depth, err := strconv.Atoi(args[idx+1])
			if err != nil || depth < 1 || depth > mcpMaxTraversalDepth {
				return "", nil, false
			}
			toolArgs["depth"] = depth
		}
		return "devmap_blast", toolArgs, true

	case "suspects":
		// Expected CLI shape: ["suspects", "--since", "<rev>", ("--depth", "<D>",)? "--", "<symptom>"]
		if len(args) < 5 || args[1] != "--since" || args[2] == "" || len(args[2]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"since":     args[2],
		}
		idx := 3
		if idx+2 < len(args) && args[idx] == "--depth" {
			depth, err := strconv.Atoi(args[idx+1])
			if err != nil || depth < 1 || depth > mcpMaxTraversalDepth {
				return "", nil, false
			}
			toolArgs["depth"] = depth
			idx += 2
		}
		if idx+2 != len(args) || args[idx] != "--" || args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs["symptom"] = args[idx+1]
		return "devmap_suspects", toolArgs, true

	case "skeleton":
		// Expected CLI shape: ["skeleton", "--budget", "<N>", "--", "<file>"]
		if len(args) != 5 || args[1] != "--budget" || args[3] != "--" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget || args[4] == "" || len(args[4]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		return "devmap_skeleton", map[string]any{
			"repo_path": c.Root,
			"file":      args[4],
			"budget":    budget,
		}, true

	case "literals":
		// Expected CLI shape: ["literals", ("--exact",)? "--budget", "<N>", "--", "<query>"]
		idx := 1
		exact := false
		if idx < len(args) && args[idx] == "--exact" {
			exact = true
			idx++
		}
		if idx+4 != len(args) || args[idx] != "--budget" || args[idx+2] != "--" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[idx+1])
		if err != nil || budget < 1 || budget > mcpMaxBudget || args[idx+3] == "" || len(args[idx+3]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"query":     args[idx+3],
			"budget":    budget,
		}
		if exact {
			toolArgs["exact"] = true
		}
		return "devmap_literals", toolArgs, true

	case "doc-drift":
		// Expected CLI shape: ["doc-drift", "--budget", "<N>", ("--", "<p1>", ...)?]
		if len(args) < 3 || args[1] != "--budget" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"budget":    budget,
		}
		if len(args) > 3 {
			if args[3] != "--" {
				return "", nil, false
			}
			paths := args[4:]
			if len(paths) > maxDocDriftTargets {
				return "", nil, false
			}
			for _, p := range paths {
				if p == "" || len(p) > mcpMaxTargetBytes {
					return "", nil, false
				}
			}
			if len(paths) > 0 {
				toolArgs["paths"] = paths
			}
		}
		return "devmap_doc_drift", toolArgs, true

	case "routes":
		// Expected CLI shape: ["routes", "--budget", "<N>", ("--filter", "<F>")?]
		if len(args) != 3 && len(args) != 5 {
			return "", nil, false
		}
		if args[1] != "--budget" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"budget":    budget,
		}
		if len(args) == 5 {
			if args[3] != "--filter" || args[4] == "" || len(args[4]) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["filter"] = args[4]
		}
		return "devmap_routes", toolArgs, true

	case "api-impact":
		// Expected CLI shape: ["api-impact", "--", "<route>"]
		if len(args) != 3 || args[1] != "--" || args[2] == "" || len(args[2]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		return "devmap_api_impact", map[string]any{
			"repo_path": c.Root,
			"route":     args[2],
		}, true

	case "cypher":
		// Expected CLI shape: ["cypher", ("--limit", "<L>",)? "--", "<query>"]
		idx := 1
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		if idx+2 < len(args) && args[idx] == "--limit" {
			limit, err := strconv.Atoi(args[idx+1])
			if err != nil || limit < 1 || limit > maxCypherLimit {
				return "", nil, false
			}
			toolArgs["limit"] = limit
			idx += 2
		}
		if idx+2 != len(args) || args[idx] != "--" || args[idx+1] == "" || len(args[idx+1]) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs["query"] = args[idx+1]
		return "devmap_cypher", toolArgs, true

	case "preview":
		// Expected CLI shapes:
		//   ["preview", "--file=<file>", "--content=-"]
		//   ["preview", "--file", "<file>", "--content", "-", ("--budget", "<N>")?, ("--min-confidence", "<F>")?]
		if len(stdin) > maxPreviewContentBytes {
			return "", nil, false
		}
		var file, contentSrc string
		hasBudget := false
		budget := 0
		hasMinConf := false
		minConf := 0.0
		for i := 1; i < len(args); i++ {
			a := args[i]
			switch {
			case strings.HasPrefix(a, "--file="):
				file = strings.TrimPrefix(a, "--file=")
			case a == "--file" && i+1 < len(args):
				i++
				file = args[i]
			case strings.HasPrefix(a, "--content="):
				contentSrc = strings.TrimPrefix(a, "--content=")
			case a == "--content" && i+1 < len(args):
				i++
				contentSrc = args[i]
			case strings.HasPrefix(a, "--budget="):
				b, err := strconv.Atoi(strings.TrimPrefix(a, "--budget="))
				if err != nil || b < 1 || b > mcpMaxBudget {
					return "", nil, false
				}
				budget = b
				hasBudget = true
			case a == "--budget" && i+1 < len(args):
				i++
				b, err := strconv.Atoi(args[i])
				if err != nil || b < 1 || b > mcpMaxBudget {
					return "", nil, false
				}
				budget = b
				hasBudget = true
			case strings.HasPrefix(a, "--min-confidence="):
				mc, ok := parseWarmConfidence(strings.TrimPrefix(a, "--min-confidence="))
				if !ok {
					return "", nil, false
				}
				minConf = mc
				hasMinConf = true
			case a == "--min-confidence" && i+1 < len(args):
				i++
				mc, ok := parseWarmConfidence(args[i])
				if !ok {
					return "", nil, false
				}
				minConf = mc
				hasMinConf = true
			default:
				return "", nil, false
			}
		}
		if file == "" || len(file) > mcpMaxTargetBytes || contentSrc != "-" {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"file":      file,
			"content":   string(stdin),
		}
		if hasBudget {
			toolArgs["budget"] = budget
		}
		if hasMinConf {
			toolArgs["min_confidence"] = minConf
		}
		return "devmap_preview", toolArgs, true

	case "diff-check":
		// Expected CLI shapes:
		//   ["diff-check", "--since=<rev>", ("--head=<rev>")?]
		//   ["diff-check", "--since", "<rev>", ("--head", "<rev>")?]
		var since, head string
		for i := 1; i < len(args); i++ {
			a := args[i]
			switch {
			case strings.HasPrefix(a, "--since="):
				since = strings.TrimPrefix(a, "--since=")
			case a == "--since" && i+1 < len(args):
				i++
				since = args[i]
			case strings.HasPrefix(a, "--head="):
				head = strings.TrimPrefix(a, "--head=")
			case a == "--head" && i+1 < len(args):
				i++
				head = args[i]
			default:
				return "", nil, false
			}
		}
		if !validWarmRev(since) {
			return "", nil, false
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"since":     since,
		}
		if head != "" {
			if !validWarmRev(head) {
				return "", nil, false
			}
			toolArgs["head"] = head
		}
		return "devmap_diff_check", toolArgs, true

	case "breaking-check":
		// Expected CLI shapes:
		//   ["breaking-check", "--base=<rev>", "--head=<rev>"]
		//   ["breaking-check", "--base", "<rev>", "--head", "<rev>"]
		var base, head string
		for i := 1; i < len(args); i++ {
			a := args[i]
			switch {
			case strings.HasPrefix(a, "--base="):
				base = strings.TrimPrefix(a, "--base=")
			case a == "--base" && i+1 < len(args):
				i++
				base = args[i]
			case strings.HasPrefix(a, "--head="):
				head = strings.TrimPrefix(a, "--head=")
			case a == "--head" && i+1 < len(args):
				i++
				head = args[i]
			default:
				return "", nil, false
			}
		}
		if !validWarmRev(base) || !validWarmRev(head) {
			return "", nil, false
		}
		return "devmap_breaking_check", map[string]any{
			"repo_path": c.Root,
			"base":      base,
			"head":      head,
		}, true

	case "diagnostics":
		// Expected CLI shape: ["diagnostics", "--budget", "<N>", ("--path", "<p>")*, ("--no-churn")?]
		if len(args) < 3 || args[1] != "--budget" {
			return "", nil, false
		}
		budget, err := strconv.Atoi(args[2])
		if err != nil || budget < 1 || budget > mcpMaxBudget {
			return "", nil, false
		}
		var paths []string
		noChurn := false
		for i := 3; i < len(args); i++ {
			switch args[i] {
			case "--path":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				p := args[i]
				if p == "" || len(p) > mcpMaxTargetBytes || strings.ContainsAny(p, "\x00\r\n") {
					return "", nil, false
				}
				paths = append(paths, p)
			case "--no-churn":
				noChurn = true
			default:
				return "", nil, false
			}
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
			"check":     "snapshot",
			"budget":    budget,
		}
		if len(paths) > 0 {
			toolArgs["paths"] = paths
		}
		if noChurn {
			toolArgs["no_churn"] = true
		}
		return "devmap_diagnostics", toolArgs, true

	case "shape-check":
		// Expected CLI shapes:
		//   ["shape-check", "."]
		//   ["shape-check", ".", "--filter=<F>"]
		//   ["shape-check", ".", "--filter", "<F>"]
		idx := 1
		if idx < len(args) && args[idx] == "." {
			idx++
		}
		var filter string
		for i := idx; i < len(args); i++ {
			a := args[i]
			switch {
			case strings.HasPrefix(a, "--filter="):
				filter = strings.TrimPrefix(a, "--filter=")
			case a == "--filter" && i+1 < len(args):
				i++
				filter = args[i]
			default:
				return "", nil, false
			}
		}
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		if filter != "" {
			if strings.HasPrefix(filter, "-") || strings.ContainsAny(filter, "\x00\r\n") || len(filter) > mcpMaxTargetBytes {
				return "", nil, false
			}
			toolArgs["filter"] = filter
		}
		return "devmap_shape_check", toolArgs, true

	case "access":
		// Expected CLI shapes:
		//   ["access", "--", "<t1>", ("<t2>", ...)?]
		//   ["access", ("--depth", "<D>")?, ("--budget", "<N>")?, ("--limit", "<L>")?, "--", "<t1>", ...]
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		idx := 1
		for idx < len(args) && args[idx] != "--" {
			switch args[idx] {
			case "--depth":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				depth, err := strconv.Atoi(args[idx+1])
				if err != nil || depth < 1 || depth > mcpMaxTraversalDepth {
					return "", nil, false
				}
				toolArgs["depth"] = depth
				idx += 2
			case "--budget":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				budget, err := strconv.Atoi(args[idx+1])
				if err != nil || budget < 1 || budget > mcpMaxBudget {
					return "", nil, false
				}
				toolArgs["budget"] = budget
				idx += 2
			case "--limit":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				limit, err := strconv.Atoi(args[idx+1])
				if err != nil || limit < 1 || limit > maxCypherLimit {
					return "", nil, false
				}
				toolArgs["limit"] = limit
				idx += 2
			default:
				return "", nil, false
			}
		}
		if idx >= len(args) || args[idx] != "--" {
			return "", nil, false
		}
		targets := args[idx+1:]
		if len(targets) < 1 || len(targets) > mcpMaxAccessTargets {
			return "", nil, false
		}
		for _, t := range targets {
			if t == "" || strings.HasPrefix(t, "-") || strings.ContainsAny(t, "\x00\r\n") || len(t) > mcpMaxTargetBytes {
				return "", nil, false
			}
		}
		if len(targets) == 1 {
			toolArgs["target"] = targets[0]
		} else {
			toolArgs["targets"] = targets
		}
		return "devmap_access", toolArgs, true

	case "writers":
		// Expected CLI shape:
		//   ["writers", ("--depth", "<D>")?, ("--budget", "<N>")?, ("--limit", "<L>")?, "--", "<target>"]
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		idx := 1
		for idx < len(args) && args[idx] != "--" {
			switch args[idx] {
			case "--depth":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				depth, err := strconv.Atoi(args[idx+1])
				if err != nil || depth < 1 || depth > mcpMaxTraversalDepth {
					return "", nil, false
				}
				toolArgs["depth"] = depth
				idx += 2
			case "--budget":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				budget, err := strconv.Atoi(args[idx+1])
				if err != nil || budget < 1 || budget > mcpMaxBudget {
					return "", nil, false
				}
				toolArgs["budget"] = budget
				idx += 2
			case "--limit":
				if idx+1 >= len(args) {
					return "", nil, false
				}
				limit, err := strconv.Atoi(args[idx+1])
				if err != nil || limit < 1 || limit > maxCypherLimit {
					return "", nil, false
				}
				toolArgs["limit"] = limit
				idx += 2
			default:
				return "", nil, false
			}
		}
		if idx+2 != len(args) || args[idx] != "--" {
			return "", nil, false
		}
		target := args[idx+1]
		if target == "" || strings.HasPrefix(target, "-") || strings.ContainsAny(target, "\x00\r\n") || len(target) > mcpMaxTargetBytes {
			return "", nil, false
		}
		toolArgs["target"] = target
		return "devmap_writers", toolArgs, true

	case "clones":
		// Expected CLI shape: ["clones", ("--budget", "<N>")?, ("--path", "<file>")?]
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		for i := 1; i < len(args); i++ {
			switch args[i] {
			case "--budget":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				budget, err := strconv.Atoi(args[i])
				if err != nil || budget < 1 || budget > mcpMaxBudget {
					return "", nil, false
				}
				toolArgs["budget"] = budget
			case "--path":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				p := args[i]
				if p == "" || strings.HasPrefix(p, "-") || strings.ContainsAny(p, "\x00\r\n") || len(p) > mcpMaxTargetBytes {
					return "", nil, false
				}
				toolArgs["path"] = p
			default:
				return "", nil, false
			}
		}
		return "devmap_clones", toolArgs, true

	case "repo-map":
		// Expected CLI shape: ["repo-map", ("--budget", "<N>")?, ("--focus-path", "<p>")*, ("--min-confidence", "<F>")?]
		toolArgs := map[string]any{
			"repo_path": c.Root,
		}
		var focusPaths []string
		for i := 1; i < len(args); i++ {
			switch args[i] {
			case "--budget":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				budget, err := strconv.Atoi(args[i])
				if err != nil || budget < 1 || budget > mcpMaxBudget {
					return "", nil, false
				}
				toolArgs["budget"] = budget
			case "--focus-path":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				p := args[i]
				if p == "" || strings.HasPrefix(p, "-") || strings.ContainsAny(p, "\x00\r\n") || len(p) > mcpMaxTargetBytes {
					return "", nil, false
				}
				focusPaths = append(focusPaths, p)
			case "--min-confidence":
				if i+1 >= len(args) {
					return "", nil, false
				}
				i++
				mc, ok := parseWarmConfidence(args[i])
				if !ok {
					return "", nil, false
				}
				toolArgs["min_confidence"] = mc
			default:
				return "", nil, false
			}
		}
		if len(focusPaths) > maxDocDriftTargets {
			return "", nil, false
		}
		if len(focusPaths) > 0 {
			toolArgs["focus_paths"] = focusPaths
		}
		return "devmap_repo_map", toolArgs, true

	default:
		return "", nil, false
	}
}

func validWarmRev(rev string) bool {
	return rev != "" && !strings.HasPrefix(rev, "-") && !strings.ContainsAny(rev, "\x00\r\n") && len(rev) <= mcpMaxTargetBytes
}

func parseWarmBudgetDepth(rawBudget, rawDepth string) (int, int, bool) {
	budget, err := strconv.Atoi(rawBudget)
	if err != nil || budget < 1 || budget > mcpMaxBudget {
		return 0, 0, false
	}
	depth, err := strconv.Atoi(rawDepth)
	if err != nil || depth < 1 || depth > mcpMaxTraversalDepth {
		return 0, 0, false
	}
	return budget, depth, true
}

func parseWarmConfidence(raw string) (float64, bool) {
	v, err := strconv.ParseFloat(raw, 64)
	if err != nil || math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v > 1 {
		return 0, false
	}
	return v, true
}

func validWarmRung(r string) bool {
	return r == "deterministic" || r == "high" || r == "speculative"
}

func validWarmTargets(targets []string) bool {
	if len(targets) < 1 || len(targets) > mcpMaxNeighborTargets {
		return false
	}
	for _, t := range targets {
		if t == "" || len(t) > mcpMaxTargetBytes {
			return false
		}
	}
	return true
}

func (c *Client) callWarmTool(
	ctx context.Context,
	sess *mcpSession,
	cliCmd string,
	toolName string,
	toolArgs map[string]any,
	into any,
) (retry bool, err error) {
	rawResult, err := sess.roundTrip(ctx, "tools/call", map[string]any{
		"name":      toolName,
		"arguments": toolArgs,
	})
	if err != nil {
		if errors.Is(err, errCapped) {
			return false, fmt.Errorf("devmap %s failed: %w", cliCmd, errCapped)
		}
		var rpcErr *rpcErrorObj
		if errors.As(err, &rpcErr) && isUnsupportedWarmToolError(cliCmd, rpcErr.Code, rpcErr.Message) {
			return false, errWarmToolUnsupported
		}
		if ctx.Err() != nil {
			if tail := sess.stderrTail(); tail != "" {
				return false, fmt.Errorf("devmap %s timed out or cancelled: %w (stderr: %s)", cliCmd, ctx.Err(), tail)
			}
			return false, fmt.Errorf("devmap %s timed out or cancelled: %w", cliCmd, ctx.Err())
		}
		// If the child died unexpectedly between calls, allow one clean restart.
		return !sess.isAlive(), fmt.Errorf("devmap %s failed over warm MCP: %w", cliCmd, err)
	}

	outLimit := c.maxOutput
	if outLimit <= 0 {
		outLimit = defaultMaxOutput
	}
	if len(rawResult) > outLimit {
		return false, fmt.Errorf("devmap %s failed: %w", cliCmd, errCapped)
	}

	var callRes struct {
		IsError           bool            `json:"isError"`
		StructuredContent json.RawMessage `json:"structuredContent"`
		Content           []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"content"`
	}
	if err := json.Unmarshal(rawResult, &callRes); err != nil {
		return false, fmt.Errorf("devmap %s returned unparseable MCP tool envelope: %w", cliCmd, err)
	}

	if callRes.IsError {
		var parts []string
		for _, item := range callRes.Content {
			if strings.TrimSpace(item.Text) != "" {
				parts = append(parts, strings.TrimSpace(item.Text))
			}
		}
		msg := strings.Join(parts, "; ")
		if msg == "" {
			msg = "unknown MCP tool error"
		}
		if strings.Contains(msg, "binary_replaced:") {
			return true, fmt.Errorf("devmap %s detected binary replacement: %s", cliCmd, msg)
		}
		if isUnsupportedWarmToolResult(cliCmd, msg) {
			return false, errWarmToolUnsupported
		}
		return false, fmt.Errorf("devmap %s failed: %s", cliCmd, msg)
	}

	if len(callRes.StructuredContent) == 0 {
		return false, fmt.Errorf("devmap %s returned MCP result without structuredContent", cliCmd)
	}
	if len(callRes.StructuredContent) > outLimit {
		return false, fmt.Errorf("devmap %s failed: %w", cliCmd, errCapped)
	}

	var attribution struct {
		Repository struct {
			Root  string `json:"root"`
			Store string `json:"store"`
		} `json:"repository"`
	}
	if err := json.Unmarshal(callRes.StructuredContent, &attribution); err != nil {
		return false, fmt.Errorf("devmap %s returned unparseable repository attribution: %w", cliCmd, err)
	}
	if attribution.Repository.Root == "" {
		return false, fmt.Errorf("devmap %s returned empty repository.root attribution", cliCmd)
	}
	gotRoot := canonicalRepoRoot(attribution.Repository.Root)
	if gotRoot != sess.rootCanon {
		return false, fmt.Errorf(
			"devmap %s repository.root mismatch: server answered for %q, expected %q",
			cliCmd, gotRoot, sess.rootCanon,
		)
	}

	if err := json.Unmarshal(bytes.TrimSpace(callRes.StructuredContent), into); err != nil {
		return false, fmt.Errorf("devmap %s returned unparseable output: %w", cliCmd, err)
	}
	return false, nil
}

func isUnsupportedWarmToolError(cliCmd string, code int, msg string) bool {
	if code != -32602 {
		return false
	}
	lower := strings.ToLower(msg)
	if strings.Contains(lower, "unknown tool") {
		return true
	}
	if cliCmd == "diagnostics" && strings.Contains(lower, "dead_symbols") && strings.Contains(lower, "graph_health") && !strings.Contains(lower, "snapshot") {
		return true
	}
	if cliCmd == "access" && (strings.Contains(lower, "unknown field `targets`") || strings.Contains(lower, "unknown argument") && strings.Contains(lower, "targets") || strings.Contains(lower, "missing field `target`")) {
		return true
	}
	return false
}

func isUnsupportedWarmToolResult(cliCmd, msg string) bool {
	lower := strings.ToLower(msg)
	if cliCmd == "diagnostics" && strings.Contains(lower, "dead_symbols") && strings.Contains(lower, "graph_health") && !strings.Contains(lower, "snapshot") {
		return true
	}
	if cliCmd == "access" && (strings.Contains(lower, "unknown field `targets`") || strings.Contains(lower, "unknown argument") && strings.Contains(lower, "targets") || strings.Contains(lower, "missing field `target`")) {
		return true
	}
	return false
}

func (s *mcpSession) listTools(ctx context.Context) (map[string]map[string]bool, error) {
	s.toolsMu.Lock()
	if s.toolsLoaded {
		props := s.toolProps
		s.toolsMu.Unlock()
		return props, nil
	}
	s.toolsMu.Unlock()

	raw, err := s.roundTrip(ctx, "tools/list", map[string]any{})
	if err != nil {
		return nil, err
	}
	var parsed struct {
		Tools []struct {
			Name        string `json:"name"`
			InputSchema struct {
				Properties map[string]json.RawMessage `json:"properties"`
			} `json:"inputSchema"`
		} `json:"tools"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		return nil, err
	}
	props := make(map[string]map[string]bool, len(parsed.Tools))
	for _, t := range parsed.Tools {
		if t.Name == "" {
			continue
		}
		p := make(map[string]bool, len(t.InputSchema.Properties))
		for k := range t.InputSchema.Properties {
			p[k] = true
		}
		props[t.Name] = p
	}
	s.toolsMu.Lock()
	s.toolProps = props
	s.toolsLoaded = true
	s.toolsMu.Unlock()
	return props, nil
}

// HasWarmTool reports whether this client has an active warm MCP session that
// advertises toolName in `tools/list`. Returns false if warm MCP is disabled,
// unsupported, or the tool is not advertised.
func (c *Client) HasWarmTool(ctx context.Context, toolName string) bool {
	return c.warmToolProps(ctx, toolName) != nil
}

// HasWarmToolParam reports whether this client's warm MCP session advertises
// toolName with an inputSchema property named param.
func (c *Client) HasWarmToolParam(ctx context.Context, toolName, param string) bool {
	props := c.warmToolProps(ctx, toolName)
	if props == nil {
		return false
	}
	return props[param]
}

func (c *Client) warmToolProps(ctx context.Context, toolName string) map[string]bool {
	if c == nil || toolName == "" {
		return nil
	}
	if c.warmShared && c.probeParent != nil {
		return c.probeParent.warmToolProps(ctx, toolName)
	}
	c.warmMu.Lock()
	enabled := c.warmEnabled && !c.warmDisabled
	ownerGone := c.ownerCtx != nil && c.ownerCtx.Err() != nil
	c.warmMu.Unlock()
	if !enabled || ownerGone {
		return nil
	}
	sess, err := c.getOrStartWarmSession(ctx)
	if err != nil {
		if errors.Is(err, errWarmUnsupported) {
			c.warmMu.Lock()
			c.warmDisabled = true
			c.warmMu.Unlock()
		}
		return nil
	}
	tools, err := sess.listTools(ctx)
	if err != nil {
		return nil
	}
	return tools[toolName]
}

// AccessRaw queries read/write access provenance for 1..32 targets, routing
// through the warm MCP session when enabled and supported, and falling back to
// `devmap --json access -- <targets...>` otherwise.
func (c *Client) AccessRaw(ctx context.Context, timeout time.Duration, maxOutputBytes int, targets ...string) ([]byte, error) {
	if c == nil {
		return nil, errors.New("no devmap client configured")
	}
	if len(targets) == 0 || len(targets) > mcpMaxAccessTargets {
		return nil, fmt.Errorf("access requires 1..%d targets, got %d", mcpMaxAccessTargets, len(targets))
	}
	for _, t := range targets {
		if t == "" || strings.HasPrefix(t, "-") || strings.ContainsAny(t, "\x00\r\n") || len(t) > mcpMaxTargetBytes {
			return nil, fmt.Errorf("access target rejected: %q", t)
		}
	}
	if timeout <= 0 {
		timeout = c.Timeout
	}
	args := append([]string{"access", "--"}, targets...)

	// Try warm MCP first if enabled on this client (or its shared parent).
	var raw json.RawMessage
	if handled, err := c.decodeWarmMCPWithStdin(ctx, &raw, timeout, nil, args...); handled {
		if err != nil {
			return nil, err
		}
		if maxOutputBytes > 0 && len(raw) > maxOutputBytes {
			return nil, fmt.Errorf("devmap access failed: %w", errCapped)
		}
		return bytes.TrimSpace(raw), nil
	}

	// CLI fallback with optional custom output cap.
	cliClient := c
	if maxOutputBytes > 0 && maxOutputBytes != c.maxOutput {
		cliClient = &Client{
			Binary:    c.Binary,
			Root:      c.Root,
			Timeout:   timeout,
			Budget:    c.Budget,
			Env:       c.Env,
			maxOutput: maxOutputBytes,
			maxStderr: c.maxStderr,
		}
	}
	out, err := cliClient.invoke(ctx, timeout, nil, args...)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("access")
	}
	return bytes.TrimSpace(out.stdout), nil
}
