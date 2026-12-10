package store

// The served transport: the same process boundary, without a fork per call.
//
// Every store call used to be its own `dcstore` process. Measured from this
// package against the release binary on an idle machine, that was ~2.1ms of a
// ~3.9ms `diagnose` — more than half of every lease check on the write gate
// spent starting a process rather than answering a question, on the path whose
// own comment in store.go notes that "every Diagnose on the write gate and
// every Acquire comes through here". Pooled and warm, the same call measures
// ~0.03ms; both figures move with machine load, and the ratio narrows under it.
//
// What this does *not* change is the boundary. The store is still another
// process, reached over stdio, built by another toolchain: CGO_ENABLED=0, the
// single static binary, cross-compilation and crash isolation are all
// properties of the boundary being a process, and all of them survive. The
// alternatives that remove the process — cgo bindings, a shared library loaded
// at runtime, or the store compiled to wasm — each give up at least one, and
// wasm gives up the lease guarantee itself: SQLite under WASI has no POSIX file
// locking and no WAL, and dc-store refuses to open a database it cannot put in
// WAL mode.
//
// So the process stays and the *fork* goes. A child is started once and
// answers many requests over its stdin and stdout, holding one SQLite
// connection open across them — which removes the connection setup and the
// schema verification from the per-call cost as well.
//
// Two properties are load-bearing:
//
//   - **Children are pooled, not shared.** A single serialised child would
//     still be correct, but it would quietly convert concurrent acquires
//     within one harness into a queue, and the mutual exclusion this store
//     exists to provide is tested by racing them for real
//     (nAcquireElectsExactlyOneHolder). Several children keep that a race
//     between SQLite writers, which is what the partial unique index is there
//     to settle.
//   - **A child that misses a deadline is destroyed, never reused.** The reply
//     to a timed-out request may still be in flight, and a connection whose
//     stream position is unknown would answer the *next* caller with the
//     previous caller's document. Nothing about that would look like an error.

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// serveMaxChildren bounds how many persistent store processes one client
	// keeps alive. It is a concurrency width, not a queue depth: callers past
	// it wait for a child rather than starting another.
	serveMaxChildren = 8

	// serveHeaderLimit bounds a status or length header. Headers are a word or
	// a short decimal number; a peer sending more than this is one that will
	// never send the newline being waited for.
	serveHeaderLimit = 32

	// serveFramingVersion is the length-prefixed framing protocol version
	// negotiated on the first line of a `dcstore serve` session.
	serveFramingVersion = 1

	// serveVersionPrefix opens both the client's framing handshake line and
	// the server's acknowledgement line (`dcstore-serve/<version>\n`).
	serveVersionPrefix = "dcstore-serve/"

	// serveStderrLimit bounds what is retained from a child's stderr. The
	// stream is drained regardless of this cap — a child that blocks writing
	// to a full stderr pipe never answers, which is the failure the MCP client
	// records at its own boundary — but only this much is kept to explain a
	// failure with.
	serveStderrLimit = 64 << 10

	// serveWaitDelay bounds how long descendants may keep holding the stdio
	// pipes after the child itself is gone, before Wait stops waiting on them.
	serveWaitDelay = 3 * time.Second

	// serveIdleTTL is how long a child may sit idle in the pool before it is
	// ended. It is what bounds the processes of a client nobody closed.
	//
	// Before it, an idle child lived until Close or until this process exited,
	// and the second was taken as a guarantee: "closing this process's ends of
	// the pipes lets each child read EOF". It is not one in a process that
	// outlives its clients. A Manvi test binary built a client per test case,
	// never closed one, and ran `-count=200` for three hours: it held 7,517
	// `dcstore serve` processes, each with its deleted test database still
	// open, and the account came within ~900 processes of its per-user limit.
	//
	// Both bounds on the value:
	//   - Lower: longer than any gap between calls the warm path is meant to
	//     cover, including a harness turn and a test under host load. A call
	//     after a longer gap pays one process start (~2ms), not an error.
	//   - Upper: a caller leaking clients at rate r holds about r × TTL
	//     processes. At the ~115 leaked clients a minute measured on that run,
	//     one minute holds ~115, far below a per-user process limit of ~10,000.
	serveIdleTTL = time.Minute
)

// errStoreFatal marks a served reply the child reported as a failure.
//
// It stands in for the exit code the one-shot path carries. decodeReply
// classifies a reply partly by whether the process failed, and four commands
// treat `ok:false` as a real answer rather than a fault — Renew reads it as
// "the lease had already expired". Without this, a served store that broke
// while renewing would be reported to the caller as an expired lease, and the
// turn would carry on having been told something false about its own state.
var errStoreFatal = errors.New("the store reported a failure")

// errServeUnsupported reports that the binary does not understand `serve`.
//
// It is not a store failure: a binary predating the served transport refuses
// the command from argv and exits before reading a single byte of the request,
// so nothing was applied and the call is safe to make again over the one-shot
// path.
var errServeUnsupported = errors.New("the store binary does not support serve")

// errPreHandshakeServe reports that the binary understands `serve` but predates
// the `dcstore-serve/<version>` framing handshake. The pool falls back to
// sending requests without a handshake header on a fresh child.
var errPreHandshakeServe = errors.New("the store binary speaks pre-handshake serve framing")

// FramingVersionError reports an incompatible `dcstore serve` framing protocol
// version between the Go host and the `dcstore` binary.
type FramingVersionError struct {
	ClientVersion int
	ServerVersion int
	Message       string
}

func (e *FramingVersionError) Error() string {
	if e.Message != "" {
		return fmt.Sprintf("store: serve framing version mismatch (client=%d, server=%d): %s",
			e.ClientVersion, e.ServerVersion, e.Message)
	}
	return fmt.Sprintf("store: serve framing version mismatch (client=%d, server=%d)",
		e.ClientVersion, e.ServerVersion)
}

// servedChild is one persistent dcstore process.
type servedChild struct {
	// dbID is the identity (device and inode) of the database file as it was
	// when this child was started, nil when the path did not exist. The child
	// opens the store once, for its whole session, so it keeps answering from
	// that file after the path has been deleted or replaced: a pool that never
	// compared identities reported a replaced database healthy and let two
	// clients each lease the same task, one on each file.
	dbID os.FileInfo

	cmd    *exec.Cmd
	stdin  io.WriteCloser
	stdout *bufio.Reader

	mu     sync.Mutex
	stderr proc.CappedBuffer

	// idleSince is when the pool last parked this child. Written by put and
	// read by take and reap, all under the pool's mutex.
	idleSince time.Time

	// handshaked records whether this child has already completed the
	// `dcstore-serve/<version>` framing handshake (or is running in legacy
	// pre-handshake mode).
	handshaked bool

	closeOnce sync.Once
}

// serveResult is one exchange's outcome, in the shape decodeReply consumes.
type serveResult struct {
	body     []byte
	overflow bool
	fatal    bool
	// stderr is what the child has said about itself over this session. It is
	// carried because decodeReply reaches for it in the one case that is
	// genuinely broken — a reply that will not parse at all — and a served
	// child's explanation is otherwise discarded with the connection.
	stderr    []byte
	transport error
}

// startChild spawns one store process in serve mode.
// The context is the pool's lifetime, never a caller's. A child outlives any
// single call, so binding it to the context of the request that happened to
// start it would kill the pooled process the moment that request returned. The
// per-call bound is applied in runServed instead, around the exchange rather
// than around the process.
func startChild(lifetime context.Context, binary, db string) (*servedChild, error) {
	// Taken before the process starts, so a replacement that lands between this
	// stat and the child's open is seen as a mismatch on the next request
	// rather than adopted as the file the child holds.
	dbID, _ := os.Stat(db)
	// #nosec G204 -- the store binary this harness was configured with and the
	// database path it was configured with; neither reaches here from a model.
	cmd := exec.CommandContext(lifetime, binary, "--db", db, "serve")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("store: creating stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		return nil, fmt.Errorf("store: creating stdout pipe: %w", err)
	}
	stderr, err := cmd.StderrPipe()
	if err != nil {
		_ = stdin.Close()
		_ = stdout.Close()
		return nil, fmt.Errorf("store: creating stderr pipe: %w", err)
	}
	proc.ConfigureOwnGroup(cmd)
	// Killing the child is not enough to unblock Wait. Go waits for the stdio
	// copiers to finish, so a grandchild holding the write end keeps Wait
	// pending for as long as it lives. WaitDelay bounds that second wait.
	cmd.WaitDelay = serveWaitDelay
	if err := cmd.Start(); err != nil {
		_ = stdin.Close()
		_ = stdout.Close()
		_ = stderr.Close()
		return nil, fmt.Errorf("store: starting %s: %w", binary, err)
	}

	child := &servedChild{
		dbID:   dbID,
		cmd:    cmd,
		stdin:  stdin,
		stdout: bufio.NewReaderSize(stdout, 64<<10),
	}
	child.stderr.Limit = serveStderrLimit
	go child.drainStderr(stderr)
	return child, nil
}

// dbIsCurrent reports whether path still names the file this child opened. A
// path that cannot be examined, or that no longer exists, is not current: the
// child's answers can no longer be tied to anything a new process would see.
//
// A child started before the file existed is the one that created it (the store
// creates its database on first use), so it adopts the identity of the first
// file it finds there. That is the narrowest honest answer available without
// asking the child which inode it holds; a swap in that single window is not
// detectable and is the same exposure a one-shot call has.
func (c *servedChild) dbIsCurrent(path string) bool {
	now, err := os.Stat(path)
	if err != nil {
		return c.dbID == nil && errors.Is(err, fs.ErrNotExist)
	}
	if c.dbID == nil {
		c.dbID = now
		return true
	}
	return os.SameFile(c.dbID, now)
}

// drainStderr keeps the child's stderr pipe empty and keeps a bounded prefix
// of what it said, so a failure the store already explained arrives carrying
// the explanation.
func (c *servedChild) drainStderr(r io.Reader) {
	buf := make([]byte, 4<<10)
	for {
		n, err := r.Read(buf)
		if n > 0 {
			c.mu.Lock()
			_, _ = c.stderr.Write(buf[:n])
			c.mu.Unlock()
		}
		if err != nil {
			return
		}
	}
}

// diagnostics returns what the child said about itself, trimmed.
func (c *servedChild) diagnostics() string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return strings.TrimSpace(c.stderr.String())
}

// close ends the child. Closing stdin is the designed shutdown: the serve loop
// reads EOF between requests and exits zero. The kill is the backstop for a
// child that is wedged somewhere it cannot see that.
func (c *servedChild) close() {
	c.closeOnce.Do(func() {
		// Closing stdin is the designed shutdown; the group kill is the
		// backstop for a child wedged somewhere it cannot see the EOF, and it
		// reaches anything the child itself spawned.
		_ = c.stdin.Close()
		if c.cmd.Process != nil {
			proc.KillGroup(c.cmd.Process.Pid)
			_ = c.cmd.Process.Kill()
		}
		_ = c.cmd.Wait()
	})
}

// writeRequest frames one argument vector.
//
// Lengths rather than delimiters: a task's appended scope is JSON carried
// through this boundary raw, and it may legally contain newlines. A wire that
// split on them would cut such a request in half and run its front half as a
// command.
func writeRequest(w io.Writer, args []string) error {
	var frame bytes.Buffer
	frame.WriteString(strconv.Itoa(len(args)))
	frame.WriteByte('\n')
	for _, arg := range args {
		frame.WriteString(strconv.Itoa(len(arg)))
		frame.WriteByte('\n')
		frame.WriteString(arg)
	}
	_, err := w.Write(frame.Bytes())
	return err
}

// readHeader reads one bounded, newline-terminated header.
func readHeader(r *bufio.Reader) (string, error) {
	var buf []byte
	for {
		b, err := r.ReadByte()
		if err != nil {
			return "", err
		}
		if b == '\n' {
			return string(buf), nil
		}
		buf = append(buf, b)
		if len(buf) > serveHeaderLimit {
			return "", fmt.Errorf("header exceeded %d bytes without a newline", serveHeaderLimit)
		}
	}
}

// readFramedBody reads the length header and body after status ("ok" or "err")
// has already been consumed from c.stdout.
func (c *servedChild) readFramedBody(status string) serveResult {
	lengthHeader, err := readHeader(c.stdout)
	if err != nil {
		return serveResult{transport: c.streamError("reading the reply length", err)}
	}
	length, err := strconv.Atoi(strings.TrimSpace(lengthHeader))
	if err != nil || length < 0 {
		return serveResult{transport: fmt.Errorf(
			"store: the served reply declared a length of %q, which is not a byte count", lengthHeader)}
	}
	if length > maxOutput {
		// Reported the way an over-cap one-shot reply is reported, and the
		// child is not read past: the stream position is now unknown, so this
		// connection is retired by the caller rather than reused.
		return serveResult{overflow: true, transport: nil}
	}

	body := make([]byte, length)
	if _, err := io.ReadFull(c.stdout, body); err != nil {
		return serveResult{transport: c.streamError("reading the reply body", err)}
	}
	return serveResult{body: body, fatal: status == "err", stderr: []byte(c.diagnostics())}
}

// negotiateHandshake performs the `dcstore-serve/<version>` framing handshake
// on a newly started child. It returns nil when the handshake succeeded and the
// caller should proceed to send the request, or a non-nil serveResult when the
// child rejected the handshake, is a pre-serve binary, is a pre-handshake serve
// binary, or answered directly (e.g. a test double).
func (c *servedChild) negotiateHandshake(version int) *serveResult {
	line := fmt.Sprintf("%s%d\n", serveVersionPrefix, version)
	writeErr := error(nil)
	if _, err := io.WriteString(c.stdin, line); err != nil {
		writeErr = err
	}

	first, err := c.stdout.Peek(1)
	if err != nil {
		if writeErr != nil {
			res := serveResult{transport: fmt.Errorf("store: writing handshake: %w", writeErr)}
			return &res
		}
		res := serveResult{transport: c.streamError("reading the handshake reply", err)}
		return &res
	}
	if first[0] == '{' {
		res := serveResult{transport: errServeUnsupported}
		return &res
	}

	header, err := readHeader(c.stdout)
	if err != nil {
		res := serveResult{transport: c.streamError("reading the handshake header", err)}
		return &res
	}
	if rest, ok := strings.CutPrefix(header, serveVersionPrefix); ok {
		serverVersion, parseErr := strconv.Atoi(strings.TrimSpace(rest))
		if parseErr != nil {
			res := serveResult{transport: fmt.Errorf(
				"store: the served handshake opened with %q, which is not a valid framing version", header)}
			return &res
		}
		if serverVersion != version {
			res := serveResult{transport: &FramingVersionError{
				ClientVersion: version,
				ServerVersion: serverVersion,
				Message:       fmt.Sprintf("server acknowledged framing version %d", serverVersion),
			}}
			return &res
		}
		c.handshaked = true
		return nil
	}

	switch header {
	case "ok", "err":
		res := c.readFramedBody(header)
		if res.transport != nil || res.overflow {
			return &res
		}
		if header == "err" {
			var env struct {
				Code          string `json:"code"`
				Error         string `json:"error"`
				ServerVersion int    `json:"server_version"`
				ClientVersion int    `json:"client_version"`
			}
			if json.Unmarshal(res.body, &env) == nil {
				if env.Code == "framing_version_mismatch" {
					mismatch := serveResult{transport: &FramingVersionError{
						ClientVersion: version,
						ServerVersion: env.ServerVersion,
						Message:       env.Error,
					}}
					return &mismatch
				}
				if strings.Contains(env.Error, "argument count") {
					legacy := serveResult{transport: errPreHandshakeServe}
					return &legacy
				}
			}
		}
		return &res
	default:
		res := serveResult{transport: fmt.Errorf(
			"store: the served reply opened with %q, which is not a status or handshake", header)}
		return &res
	}
}

// exchange sends one request and reads one reply.
//
// It attempts the read even when the write failed, because the one write
// failure that is not a fault is a binary predating serve: it refuses the
// command from argv, prints its refusal, and exits without reading, so the
// write lands on a closed pipe and the explanation is already waiting on
// stdout.
func (c *servedChild) exchange(args []string, handshakeVersion int) serveResult {
	if !c.handshaked && handshakeVersion > 0 {
		if early := c.negotiateHandshake(handshakeVersion); early != nil {
			return *early
		}
	}

	writeErr := writeRequest(c.stdin, args)

	// A binary that predates serve answers argv rather than the protocol: it
	// refuses the command, prints the refusal as a JSON object, and exits
	// without ever reading. That is recognised here by its first byte, before
	// any header bound could apply to it — checking the parsed header instead
	// missed it, because a refusal is longer than a header is allowed to be and
	// so failed as an oversized header rather than as the fallback signal it
	// is. Getting that wrong reports a working store as a broken one.
	first, err := c.stdout.Peek(1)
	if err != nil {
		if writeErr != nil {
			return serveResult{transport: fmt.Errorf("store: writing request: %w", writeErr)}
		}
		return serveResult{transport: c.streamError("reading the reply", err)}
	}
	if first[0] == '{' {
		return serveResult{transport: errServeUnsupported}
	}

	status, err := readHeader(c.stdout)
	if err != nil {
		return serveResult{transport: c.streamError("reading the reply status", err)}
	}
	switch status {
	case "ok", "err":
	default:
		return serveResult{transport: fmt.Errorf(
			"store: the served reply opened with %q, which is not a status", status)}
	}

	return c.readFramedBody(status)
}

// streamError explains a broken stream with whatever the child said about it.
func (c *servedChild) streamError(what string, err error) error {
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		err = errors.New("the store process ended")
	}
	if diag := c.diagnostics(); diag != "" {
		return fmt.Errorf("store: %s: %w — the store reported: %s", what, err, diag)
	}
	return fmt.Errorf("store: %s: %w", what, err)
}

// servePool hands out persistent children, at most serveMaxChildren at once.
//
// The semaphore bounds how many callers may be in a store call at the same
// time, and therefore how many store processes exist; the idle list holds the
// children between calls. They are separate because a child is *not* held for
// the whole time its slot is: one that misses a deadline is destroyed and its
// slot freed for a fresh process.
//
// The idle list is LIFO. A caller that returns a child and immediately asks for
// another gets the same one back, so a harness making store calls one at a time
// keeps reusing a single warm process. Handing out the least recently used
// child instead filled the pool with eight processes to serve a caller that
// never had two calls in flight — visible as a p99 of one whole process spawn
// on an otherwise sub-millisecond call.
type servePool struct {
	once sync.Once
	sem  chan struct{}

	// lifetime bounds every child this pool starts, and cancelling it is what
	// makes Close reach a child that is mid-call. Without it, Close could only
	// end the idle ones and a wedged child would outlive the client that
	// started it.
	lifetime context.Context
	stop     context.CancelFunc

	// idleTTL overrides serveIdleTTL when positive. Tests set it before the
	// first call; nothing writes it afterwards.
	idleTTL time.Duration

	mu   sync.Mutex
	idle []*servedChild
	// reaper ends idle children that outlive the TTL. It is armed only while
	// something is idle, so a pool with nothing parked holds no timer, and
	// nothing keeps an abandoned client's pool reachable once it is empty.
	reaper *time.Timer
	// closed makes the pool terminal: put ends a child returned after Close
	// instead of parking it, and the reaper is not re-armed.
	closed bool

	// legacyFraming is latched when the binary speaks `serve` but predates the
	// `dcstore-serve/<version>` handshake, so subsequent children skip it.
	legacyFraming atomic.Bool

	// handshakeVersion overrides serveFramingVersion when non-zero (used by
	// tests to exercise version mismatch rejection).
	handshakeVersion int
}

func (p *servePool) ttl() time.Duration {
	if p.idleTTL > 0 {
		return p.idleTTL
	}
	return serveIdleTTL
}

// armReaperLocked schedules the reaper for the oldest idle child's expiry.
//
// put appends and take pops the newest, so p.idle is ordered oldest first and
// the expired children are always a prefix of it. A timer already armed is
// left alone: it fires no later than the current oldest expiry, and reap
// re-arms for whatever is oldest then.
func (p *servePool) armReaperLocked() {
	if p.closed || p.reaper != nil || len(p.idle) == 0 {
		return
	}
	wait := max(time.Until(p.idle[0].idleSince.Add(p.ttl())), 0)
	p.reaper = time.AfterFunc(wait, p.reap)
}

// reap ends every idle child past the TTL and re-arms for the rest.
//
// The children are closed outside the mutex: close waits for the process, up
// to serveWaitDelay, and a borrower must not queue behind that. An idle child
// holds no semaphore slot, so reaping one releases nothing.
func (p *servePool) reap() {
	now := time.Now()
	ttl := p.ttl()
	p.mu.Lock()
	p.reaper = nil
	n := 0
	for n < len(p.idle) && now.Sub(p.idle[n].idleSince) >= ttl {
		n++
	}
	expired := append([]*servedChild(nil), p.idle[:n]...)
	p.idle = append([]*servedChild(nil), p.idle[n:]...)
	p.armReaperLocked()
	p.mu.Unlock()
	for _, child := range expired {
		child.close()
	}
}

// init prepares the pool, deriving its lifetime from the first caller.
//
// WithoutCancel is the point: the children outlive the request that happened to
// start them, so the pool must not inherit that request's cancellation — but it
// should still inherit its values, which is what distinguishes this from
// rooting a fresh context tree beside the one the program is already using.
func (p *servePool) init(ctx context.Context) {
	p.once.Do(func() {
		lifetime, stop := context.WithCancel(context.WithoutCancel(ctx))
		// Written under the mutex because closeAll reads them without having
		// gone through init: a client closed before it was ever called must not
		// race the first call that is initialising it. Every other reader gets
		// here through init, and sync.Once orders those already.
		p.mu.Lock()
		p.sem = make(chan struct{}, serveMaxChildren)
		p.lifetime, p.stop = lifetime, stop
		p.mu.Unlock()
	})
}

// take borrows a slot, reusing an idle child or starting one for it.
func (p *servePool) take(ctx context.Context, binary, db string) (*servedChild, error) {
	p.init(ctx)
	select {
	case p.sem <- struct{}{}:
	case <-ctx.Done():
		return nil, fmt.Errorf("store: waiting for a store process: %w", ctx.Err())
	}

	// An idle child is reused only while the path still names the file it
	// opened. Checked on every borrow, so a database deleted or swapped under a
	// warm pool is noticed on the next request: the stale children are ended
	// and a fresh one opens whatever is there now (or fails to, if nothing is).
	for {
		p.mu.Lock()
		n := len(p.idle)
		if n == 0 {
			p.mu.Unlock()
			break
		}
		child := p.idle[n-1]
		p.idle = p.idle[:n-1]
		// The newest idle child is popped first, so one past the TTL means
		// every child still parked is too. It is ended rather than reused, even
		// if the reaper has not reached it yet: no child serves past the TTL.
		fresh := time.Since(child.idleSince) < p.ttl()
		p.mu.Unlock()
		if fresh && child.dbIsCurrent(db) {
			return child, nil
		}
		child.close()
	}

	// Started on its own goroutine so the caller's deadline covers the fork.
	// exec.Cmd.Start can block in the kernel, and everything that would
	// otherwise bound this child — its lifetime context, WaitDelay, the select
	// in runServed — only begins counting once Start has returned. This is the
	// same hole RunBounded closes for the one-shot path, and it is the reason
	// that path notes a wedged fork would stall the turn rather than fail it.
	//
	// nolint:contextcheck below is the design, not an oversight: the child must
	// not inherit the cancellation of whichever call happened to start it, or
	// the pooled process would die the moment that call returned. p.lifetime is
	// derived from the first caller with WithoutCancel, so values propagate and
	// cancellation does not.
	type startResult struct {
		child *servedChild
		err   error
	}
	started := make(chan startResult, 1)
	go func() {
		child, err := startChild(p.lifetime, binary, db) //nolint:contextcheck // the pool's lifetime is deliberately not the caller's
		started <- startResult{child, err}
	}()

	select {
	case result := <-started:
		if result.err != nil {
			// Release the slot: failing to start is not a reason to shrink the
			// pool permanently.
			<-p.sem
			return nil, result.err
		}
		return result.child, nil
	case <-ctx.Done():
		<-p.sem
		// The start may still complete with nobody waiting for it. That child
		// is ended here rather than left to the pool's close, because an
		// abandoned store process would otherwise hold a SQLite connection for
		// the life of the harness.
		go func() {
			if result := <-started; result.err == nil {
				result.child.close()
			}
		}()
		return nil, fmt.Errorf("store: starting a store process: %w", ctx.Err())
	}
}

// put returns a healthy child and releases its slot. It parks the child for
// reuse and arms the reaper, or ends it if the pool was closed meanwhile.
func (p *servePool) put(child *servedChild) {
	p.mu.Lock()
	if p.closed {
		p.mu.Unlock()
		child.close()
		<-p.sem
		return
	}
	child.idleSince = time.Now()
	p.idle = append(p.idle, child)
	p.armReaperLocked()
	p.mu.Unlock()
	<-p.sem
}

// retire destroys a child and releases its slot for a fresh one.
func (p *servePool) retire(child *servedChild) {
	if child != nil {
		child.close()
	}
	<-p.sem
}

// closeAll ends every child and makes the pool terminal.
//
// Cancelling the lifetime reaches a child that is mid-call, which closing the
// idle list alone cannot. It also means no further children start: a client
// that has been closed is closed, and a call made after it fails rather than
// quietly starting a process the caller believed it had released.
func (p *servePool) closeAll() {
	p.mu.Lock()
	idle, stop := p.idle, p.stop
	p.idle = nil
	p.closed = true
	if p.reaper != nil {
		p.reaper.Stop()
		p.reaper = nil
	}
	p.mu.Unlock()

	// A pool nothing ever borrowed from has no lifetime to cancel and no
	// children to end, so closing an unused client is a no-op rather than the
	// place a fresh context tree gets rooted.
	if stop != nil {
		stop()
	}
	for _, child := range idle {
		child.close()
	}
}

// runServed performs one call over a pooled persistent child.
//
// The exchange runs on its own goroutine so the caller's deadline bounds it,
// matching what RunBounded does for the one-shot path: a write to a child that
// is not reading, or a read from one that is not answering, is otherwise
// outside every bound this client advertises.
func (c *Client) runServed(ctx context.Context, command string, args []string) (serveResult, error) {
	for attempt := 0; attempt < 2; attempt++ {
		child, err := c.pool.take(ctx, c.Binary, c.DB)
		if err != nil {
			return serveResult{}, err
		}

		handshakeVersion := c.pool.handshakeVersion
		if handshakeVersion == 0 {
			handshakeVersion = serveFramingVersion
		}
		if c.pool.legacyFraming.Load() {
			handshakeVersion = 0
		}

		done := make(chan serveResult, 1)
		go func() { done <- child.exchange(args, handshakeVersion) }()

		select {
		case result := <-done:
			switch {
			case errors.Is(result.transport, errPreHandshakeServe):
				c.pool.retire(child)
				c.pool.legacyFraming.Store(true)
				continue
			case errors.Is(result.transport, errServeUnsupported):
				// Not a fault, and not this child's fault either: retire it so the
				// next caller does not pay for the same discovery.
				c.pool.retire(child)
				return serveResult{}, errServeUnsupported
			case result.transport != nil:
				// The stream is broken. This is reported as the transport failure
				// it is, rather than handed on as a reply: an empty body decoded as
				// one would reach the caller as "the store returned unparseable
				// output", naming the store for a fault that was the connection's.
				c.pool.retire(child)
				return serveResult{}, result.transport
			case result.overflow:
				// A reportable outcome — the caller is told the reply was over the
				// cap — but the document was left unread, so this connection's
				// stream position is no longer known and it cannot be reused.
				c.pool.retire(child)
				return result, nil
			default:
				c.pool.put(child)
				return result, nil
			}
		case <-ctx.Done():
			// The reply may still arrive. A child whose stream holds an unread
			// document would answer the next caller with this caller's reply, so
			// it is destroyed rather than returned.
			c.pool.retire(child)
			return serveResult{}, fmt.Errorf("store: %s did not return within %s: %w",
				command, c.timeout(), ctx.Err())
		}
	}
	return serveResult{}, errPreHandshakeServe
}

// Close ends the persistent store processes this client is holding.
//
// Call it when done with a client. Without it, an idle child is still ended
// after serveIdleTTL, and every child reads EOF and exits when this process
// does — but a long-lived process that builds clients and drops them holds one
// process per client until the TTL passes, and a test binary is such a process.
func (c *Client) Close() { c.pool.closeAll() }
