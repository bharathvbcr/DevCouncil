// Package stdiorpc implements the shared Go client transport for DevCouncil's
// unified versioned framed stdio RPC protocol (`dc-stdio-rpc/1`).
//
// It replaces per-component bespoke stdio parsers with one framing, version
// negotiation, and envelope layer shared across `devmap`, `dcstore`,
// `dcverify`, and `dcgrep`, while preserving `CGO_ENABLED=0`, process-group
// isolation, bounded reads, and secret-safe error reporting.
package stdiorpc

import (
	"bufio"
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// ProtocolName is the canonical protocol identifier negotiated in HELLO/READY.
	ProtocolName = "dc-stdio-rpc"

	// ProtocolVersion is the current framing and envelope major version.
	ProtocolVersion = 1

	// HeaderPrefix opens every wire frame header: `DC-RPC/<version> <KIND>`.
	HeaderPrefix = "DC-RPC/"

	// MaxHeaderBytes caps both the frame header line and the byte-length line.
	MaxHeaderBytes = 64

	// DefaultMaxFrameBytes caps a single response payload (32 MiB).
	DefaultMaxFrameBytes = 32 << 20

	defaultStderrLimit = 64 << 10
	defaultWaitDelay   = 3 * time.Second
)

// ErrUnsupportedProtocol indicates that the binary does not speak `dc-stdio-rpc`
// (for example, an older binary that prints a one-shot JSON refusal starting
// with `{` or a legacy `ok`/`err` frame).
var ErrUnsupportedProtocol = errors.New("stdiorpc: binary does not speak dc-stdio-rpc")

// ErrFrameOverflow indicates that a frame declared a payload length exceeding
// the configured maximum. The stream position is unknown after this error, so
// callers must retire the session.
var ErrFrameOverflow = errors.New("stdiorpc: frame exceeds maximum allowed size")

// VersionMismatchError is returned when the peer rejects the requested framing
// version with a structured `unsupported_version` negotiation error.
type VersionMismatchError struct {
	RequestedVersion  int
	SupportedVersions []int
	Message           string
}

func (e *VersionMismatchError) Error() string {
	if e.Message != "" {
		return fmt.Sprintf("stdiorpc: version mismatch (requested=%d supported=%v): %s",
			e.RequestedVersion, e.SupportedVersions, e.Message)
	}
	return fmt.Sprintf("stdiorpc: unsupported framing version %d (supported: %v)",
		e.RequestedVersion, e.SupportedVersions)
}

// RPCError is a structured error envelope (`DC-RPC/1 ERR`) returned by the
// component for a request or protocol violation.
type RPCError struct {
	ID      string
	Code    string
	Message string
}

func (e *RPCError) Error() string {
	if e.Code != "" {
		return fmt.Sprintf("stdiorpc: %s: %s", e.Code, e.Message)
	}
	return fmt.Sprintf("stdiorpc: %s", e.Message)
}

// FrameHeader is a parsed `DC-RPC/<version> <KIND>` line.
type FrameHeader struct {
	Version int
	Kind    string
}

// ReadyInfo carries the capabilities and methods advertised by a component in
// its `DC-RPC/1 READY` handshake response.
type ReadyInfo struct {
	OK               bool     `json:"ok"`
	Protocol         string   `json:"protocol"`
	Version          int      `json:"version"`
	Component        string   `json:"component"`
	ComponentVersion string   `json:"component_version"`
	Capabilities     []string `json:"capabilities"`
	Methods          []string `json:"methods"`
}

// Request is a single RPC invocation sent inside a `DC-RPC/1 REQ` frame.
type Request struct {
	ID          string   `json:"id,omitempty"`
	Method      string   `json:"method"`
	Args        []string `json:"args,omitempty"`
	Stdin       string   `json:"stdin,omitempty"`
	StdinBase64 string   `json:"stdin_base64,omitempty"`
	Cwd         string   `json:"cwd,omitempty"`
}

// SetRawStdin encodes arbitrary (possibly non-UTF-8) bytes into StdinBase64.
func (r *Request) SetRawStdin(raw []byte) {
	if len(raw) == 0 {
		r.StdinBase64 = ""
		return
	}
	r.StdinBase64 = base64.StdEncoding.EncodeToString(raw)
}

// Response is a decoded `DC-RPC/1 OK` or `DC-RPC/1 ERR` envelope.
type Response struct {
	OK     bool            `json:"ok"`
	ID     string          `json:"id,omitempty"`
	Status string          `json:"status"`
	Code   string          `json:"code,omitempty"`
	Error  string          `json:"error,omitempty"`
	Result json.RawMessage `json:"result,omitempty"`
}

// DialOptions configures how a stdio-rpc child session is started.
type DialOptions struct {
	// ProtocolVersion overrides the framing version sent in HELLO (defaults to 1).
	ProtocolVersion int
	// ClientName is sent in the HELLO payload for diagnostics.
	ClientName string
	// MaxFrameBytes bounds the largest frame payload accepted (defaults to 32 MiB).
	MaxFrameBytes int
	// Env overrides cmd.Env when non-nil.
	Env []string
	// Dir sets cmd.Dir when non-empty.
	Dir string
}

// Session is a persistent framed stdio RPC connection to a child binary.
type Session struct {
	cmd           *exec.Cmd
	stdin         io.WriteCloser
	stdout        *bufio.Reader
	maxFrameBytes int
	ready         ReadyInfo

	mu        sync.Mutex
	stderr    proc.CappedBuffer
	closeOnce sync.Once
}

// Dial starts `binary` with `args`, performs the mandatory `DC-RPC/1 HELLO`
// startup handshake, and returns the negotiated session.
func Dial(ctx context.Context, binary string, args []string, opts *DialOptions) (*Session, error) {
	if opts == nil {
		opts = &DialOptions{}
	}
	version := opts.ProtocolVersion
	if version == 0 {
		version = ProtocolVersion
	}
	maxBytes := opts.MaxFrameBytes
	if maxBytes <= 0 {
		maxBytes = DefaultMaxFrameBytes
	}
	clientName := opts.ClientName
	if clientName == "" {
		clientName = "devcouncil-go"
	}

	// #nosec G204 -- caller passes a configured component binary path.
	cmd := exec.CommandContext(ctx, binary, args...)
	if opts.Env != nil {
		cmd.Env = opts.Env
	}
	if opts.Dir != "" {
		cmd.Dir = opts.Dir
	}
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("stdiorpc: creating stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		return nil, fmt.Errorf("stdiorpc: creating stdout pipe: %w", err)
	}
	stderr, err := cmd.StderrPipe()
	if err != nil {
		_ = stdin.Close()
		_ = stdout.Close()
		return nil, fmt.Errorf("stdiorpc: creating stderr pipe: %w", err)
	}
	proc.ConfigureOwnGroup(cmd)
	cmd.WaitDelay = defaultWaitDelay
	if err := cmd.Start(); err != nil {
		_ = stdin.Close()
		_ = stdout.Close()
		_ = stderr.Close()
		return nil, fmt.Errorf("stdiorpc: starting %s: %w", binary, err)
	}

	s := &Session{
		cmd:           cmd,
		stdin:         stdin,
		stdout:        bufio.NewReaderSize(stdout, 64<<10),
		maxFrameBytes: maxBytes,
	}
	s.stderr.Limit = defaultStderrLimit
	go s.drainStderr(stderr)

	if err := s.handshake(version, clientName); err != nil {
		s.Close()
		return nil, err
	}
	return s, nil
}

// Ready returns the negotiated handshake metadata from the component.
func (s *Session) Ready() ReadyInfo {
	return s.ready
}

// Diagnostics returns the bounded stderr captured from the child process.
func (s *Session) Diagnostics() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return strings.TrimSpace(s.stderr.String())
}

// Close shuts down the child process cleanly (EOF on stdin, then process-group
// kill backstop).
func (s *Session) Close() {
	s.closeOnce.Do(func() {
		_ = s.stdin.Close()
		if s.cmd != nil && s.cmd.Process != nil {
			proc.KillGroup(s.cmd.Process.Pid)
			_ = s.cmd.Process.Kill()
		}
		if s.cmd != nil {
			_ = s.cmd.Wait()
		}
	})
}

func (s *Session) drainStderr(r io.Reader) {
	buf := make([]byte, 4<<10)
	for {
		n, err := r.Read(buf)
		if n > 0 {
			s.mu.Lock()
			_, _ = s.stderr.Write(buf[:n])
			s.mu.Unlock()
		}
		if err != nil {
			return
		}
	}
}

func (s *Session) handshake(version int, clientName string) error {
	helloBody, err := json.Marshal(struct {
		Protocol string `json:"protocol"`
		Version  int    `json:"version"`
		Client   string `json:"client,omitempty"`
	}{
		Protocol: ProtocolName,
		Version:  version,
		Client:   clientName,
	})
	if err != nil {
		return fmt.Errorf("stdiorpc: encoding HELLO: %w", err)
	}
	writeErr := WriteFrame(s.stdin, version, "HELLO", helloBody)

	// Peek the first byte before enforcing header bounds: a binary predating
	// serve-rpc prints a one-shot JSON object starting with '{'.
	first, peekErr := s.stdout.Peek(1)
	if peekErr != nil {
		if writeErr != nil {
			return fmt.Errorf("stdiorpc: writing HELLO: %w", writeErr)
		}
		return s.streamError("reading handshake reply", peekErr)
	}
	if first[0] == '{' {
		return ErrUnsupportedProtocol
	}

	hdr, payload, err := ReadFrame(s.stdout, s.maxFrameBytes)
	if err != nil {
		return s.streamError("reading handshake reply", err)
	}
	if hdr.Kind == "ERR" {
		return parseErrorFrame(payload, version)
	}
	if hdr.Kind != "READY" {
		return fmt.Errorf("stdiorpc: expected READY handshake frame, got %q", hdr.Kind)
	}
	var ready ReadyInfo
	if err := json.Unmarshal(payload, &ready); err != nil {
		return fmt.Errorf("stdiorpc: decoding READY payload: %w", err)
	}
	if !ready.OK || ready.Protocol != ProtocolName {
		return fmt.Errorf("stdiorpc: unexpected READY handshake payload: protocol=%q ok=%v",
			ready.Protocol, ready.OK)
	}
	s.ready = ready
	return nil
}

// Call sends one RPC request and reads its framed response envelope.
//
// If the component returned a `DC-RPC/1 OK` frame, `*Response` is returned
// with `err == nil`. If the component returned a `DC-RPC/1 ERR` frame, both
// `*Response` and an `*RPCError` (or `*VersionMismatchError`) are returned.
func (s *Session) Call(ctx context.Context, req Request) (*Response, error) {
	type callResult struct {
		resp *Response
		err  error
	}
	done := make(chan callResult, 1)
	go func() {
		resp, err := s.callBlocking(req)
		done <- callResult{resp: resp, err: err}
	}()

	select {
	case res := <-done:
		return res.resp, res.err
	case <-ctx.Done():
		s.Close()
		return nil, ctx.Err()
	}
}

func (s *Session) callBlocking(req Request) (*Response, error) {
	body, err := json.Marshal(req)
	if err != nil {
		return nil, fmt.Errorf("stdiorpc: encoding request: %w", err)
	}
	if err := WriteFrame(s.stdin, ProtocolVersion, "REQ", body); err != nil {
		return nil, s.streamError("writing request", err)
	}
	hdr, payload, err := ReadFrame(s.stdout, s.maxFrameBytes)
	if err != nil {
		return nil, s.streamError("reading response", err)
	}
	var env Response
	if err := json.Unmarshal(payload, &env); err != nil {
		return nil, fmt.Errorf("stdiorpc: decoding response envelope: %w", err)
	}
	if hdr.Kind == "ERR" || !env.OK {
		return &env, parseErrorFrame(payload, ProtocolVersion)
	}
	if hdr.Kind != "OK" {
		return nil, fmt.Errorf("stdiorpc: unexpected response frame kind %q", hdr.Kind)
	}
	return &env, nil
}

func (s *Session) streamError(what string, err error) error {
	if errors.Is(err, ErrFrameOverflow) {
		return err
	}
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		err = errors.New("the component process ended")
	}
	if diag := s.Diagnostics(); diag != "" {
		return fmt.Errorf("stdiorpc: %s: %w — stderr: %s", what, err, diag)
	}
	return fmt.Errorf("stdiorpc: %s: %w", what, err)
}

func parseErrorFrame(payload []byte, requestedVersion int) error {
	var parsed struct {
		ID                string `json:"id"`
		Code              string `json:"code"`
		Error             string `json:"error"`
		SupportedVersions []int  `json:"supported_versions"`
		RequestedVersion  int    `json:"requested_version"`
	}
	if err := json.Unmarshal(payload, &parsed); err != nil {
		return fmt.Errorf("stdiorpc: unreadable error frame")
	}
	if parsed.Code == "unsupported_version" {
		reqVer := parsed.RequestedVersion
		if reqVer == 0 {
			reqVer = requestedVersion
		}
		return &VersionMismatchError{
			RequestedVersion:  reqVer,
			SupportedVersions: parsed.SupportedVersions,
			Message:           parsed.Error,
		}
	}
	return &RPCError{
		ID:      parsed.ID,
		Code:    parsed.Code,
		Message: parsed.Error,
	}
}

// WriteFrame writes one length-prefixed frame (`DC-RPC/<ver> <KIND>\n<len>\n<payload>`).
func WriteFrame(w io.Writer, version int, kind string, payload []byte) error {
	var frame bytes.Buffer
	frame.Grow(len(HeaderPrefix) + len(kind) + len(payload) + 24)
	frame.WriteString(HeaderPrefix)
	frame.WriteString(strconv.Itoa(version))
	frame.WriteByte(' ')
	frame.WriteString(kind)
	frame.WriteByte('\n')
	frame.WriteString(strconv.Itoa(len(payload)))
	frame.WriteByte('\n')
	frame.Write(payload)
	_, err := w.Write(frame.Bytes())
	return err
}

// ReadBoundedLine reads one newline-terminated line up to MaxHeaderBytes.
func ReadBoundedLine(r *bufio.Reader) (string, error) {
	var buf []byte
	for {
		b, err := r.ReadByte()
		if err != nil {
			return "", err
		}
		if b == '\n' {
			return string(buf), nil
		}
		if b == '\r' {
			continue
		}
		buf = append(buf, b)
		if len(buf) > MaxHeaderBytes {
			return "", fmt.Errorf("header exceeded %d bytes without a newline", MaxHeaderBytes)
		}
	}
}

// ParseFrameHeader parses a `DC-RPC/<version> <KIND>` header line.
func ParseFrameHeader(line string) (FrameHeader, error) {
	if !strings.HasPrefix(line, HeaderPrefix) {
		return FrameHeader{}, fmt.Errorf("frame header %q does not start with %q", line, HeaderPrefix)
	}
	rest := strings.TrimPrefix(line, HeaderPrefix)
	verStr, kind, ok := strings.Cut(rest, " ")
	if !ok || kind == "" {
		return FrameHeader{}, fmt.Errorf("frame header %q missing frame kind", line)
	}
	ver, err := strconv.Atoi(verStr)
	if err != nil || ver < 0 {
		return FrameHeader{}, fmt.Errorf("frame header version %q is not a valid integer", verStr)
	}
	return FrameHeader{Version: ver, Kind: kind}, nil
}

// ReadFrame reads one length-prefixed frame with bounded header and payload caps.
func ReadFrame(r *bufio.Reader, maxFrameBytes int) (FrameHeader, []byte, error) {
	if maxFrameBytes <= 0 {
		maxFrameBytes = DefaultMaxFrameBytes
	}
	headerLine, err := ReadBoundedLine(r)
	if err != nil {
		return FrameHeader{}, nil, err
	}
	hdr, err := ParseFrameHeader(headerLine)
	if err != nil {
		return FrameHeader{}, nil, err
	}
	lenLine, err := ReadBoundedLine(r)
	if err != nil {
		return FrameHeader{}, nil, err
	}
	length, err := strconv.Atoi(strings.TrimSpace(lenLine))
	if err != nil || length < 0 {
		return FrameHeader{}, nil, fmt.Errorf("frame declared invalid byte length %q", lenLine)
	}
	if length > maxFrameBytes {
		return FrameHeader{}, nil, fmt.Errorf("%w: %d > %d", ErrFrameOverflow, length, maxFrameBytes)
	}
	// Memory follows arrived bytes via io.LimitReader rather than allocating
	// `length` up front for an untrusted peer.
	limited := io.LimitReader(r, int64(length))
	body, err := io.ReadAll(limited)
	if err != nil {
		return FrameHeader{}, nil, err
	}
	if len(body) != length {
		return FrameHeader{}, nil, io.ErrUnexpectedEOF
	}
	return hdr, body, nil
}
