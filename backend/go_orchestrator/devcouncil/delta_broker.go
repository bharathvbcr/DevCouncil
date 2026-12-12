package devcouncil

import (
	"bufio"
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	slashpath "path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	// MaxDeltaPayloadBytes is the 64KB realtime delta payload ceiling (SC-001).
	MaxDeltaPayloadBytes = 64 * 1024
	// MaxBinaryBlobBytes is the 10MB exclusion threshold for binary blobs.
	MaxBinaryBlobBytes = 10 * 1024 * 1024
	// MaxReplayBatch bounds a single catch-up replay query (SC-003).
	MaxReplayBatch = 10_000
	// DefaultOwnershipTTL is how long a remote symbol edit remains active without refresh.
	DefaultOwnershipTTL = 2 * time.Minute
	// subscriberBufferSize bounds per-connection fan-out buffering before backpressure.
	subscriberBufferSize = 256
)

var (
	ErrPayloadTooLarge    = errors.New("delta payload exceeds 64KB realtime limit")
	ErrBinaryBlobExcluded = errors.New("binary blob exceeds 10MB realtime exclusion limit")
	ErrInvalidSpaceID     = errors.New("invalid space_id")
	ErrInvalidDeviceID    = errors.New("invalid device_id")
	ErrInvalidEnvelope    = errors.New("invalid base64 envelope")
)

// DeltaFrame is the zero-knowledge wire and ledger record relayed by DeltaBroker.
// Plaintext file paths, symbol names, line spans, and Mavi summaries are never
// present here — they live exclusively inside the E2EE Envelope bytes.
type DeltaFrame struct {
	Seq          uint64   `json:"seq"`
	SpaceID      string   `json:"space_id"`
	DeviceID     string   `json:"device_id"`
	KeyEpoch     uint64   `json:"key_epoch"`
	CreatedAtMs  int64    `json:"created_at_ms"`
	SizeBytes    int      `json:"size_bytes"`
	EnvelopeB64  string   `json:"envelope_b64"`
	ScopeDigests []string `json:"scope_digests,omitempty"`
}

// PublishDeltaRequest is the HTTP/in-process publish input for DeltaBroker.
type PublishDeltaRequest struct {
	SpaceID      string   `json:"space_id"`
	DeviceID     string   `json:"device_id"`
	KeyEpoch     uint64   `json:"key_epoch"`
	EnvelopeB64  string   `json:"envelope_b64"`
	BlobBytes    int64    `json:"blob_bytes,omitempty"`
	ScopeDigests []string `json:"scope_digests,omitempty"`
}

// DeltaLedger provides sequenced append-only storage with optional durable
// JSONL persistence on disk and fast in-memory indexing for sub-500ms replay
// of up to 10,000 events.
type DeltaLedger struct {
	mu      sync.RWMutex
	path    string
	file    *os.File
	bySpace map[string][]DeltaFrame
	nextSeq map[string]uint64
}

// OpenDeltaLedger opens (or creates) a sequenced delta ledger. If path is empty,
// the ledger runs in memory only.
func OpenDeltaLedger(path string) (*DeltaLedger, error) {
	l := &DeltaLedger{
		path:    path,
		bySpace: make(map[string][]DeltaFrame),
		nextSeq: make(map[string]uint64),
	}
	if path == "" {
		return l, nil
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return nil, fmt.Errorf("create delta ledger dir: %w", err)
	}
	// Stream the existing ledger a line at a time rather than holding the whole
	// file (and a string copy of it) in memory next to the index built from it.
	endsOnLineBoundary := true
	if existing, err := os.Open(path); err == nil {
		var loadErr error
		endsOnLineBoundary, loadErr = l.load(existing)
		_ = existing.Close()
		if loadErr != nil {
			return nil, fmt.Errorf("read delta ledger: %w", loadErr)
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, fmt.Errorf("read delta ledger: %w", err)
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return nil, fmt.Errorf("open delta ledger: %w", err)
	}
	if !endsOnLineBoundary {
		// The last line has no newline (a write cut short, or a hand-edited
		// file). End it here, or the next Append is glued onto it and the
		// next load can parse neither frame.
		if _, err := f.Write([]byte{'\n'}); err != nil {
			_ = f.Close()
			return nil, fmt.Errorf("terminate delta ledger tail: %w", err)
		}
	}
	l.file = f
	return l, nil
}

// load indexes every frame in r, one JSON object per line, and reports whether
// the data ended on a line boundary.
//
// A line that is not a frame is skipped, as it always was: one damaged record
// must not take the ledger down. A read that fails is returned instead, because
// a ledger indexed only up to the failure would hand out sequence numbers that
// are already on disk. Lines have no length limit for the same reason: Append
// writes whatever frame it is given, and a loader that stopped at the first
// line over some cap dropped every frame after it.
func (l *DeltaLedger) load(r io.Reader) (endsOnLineBoundary bool, err error) {
	reader := bufio.NewReaderSize(r, 64*1024)
	endsOnLineBoundary = true
	for {
		line, readErr := reader.ReadBytes('\n')
		if readErr != nil && readErr != io.EOF {
			return false, readErr
		}
		if len(line) > 0 {
			endsOnLineBoundary = line[len(line)-1] == '\n'
			if line = bytes.TrimSpace(line); len(line) > 0 {
				var frame DeltaFrame
				if json.Unmarshal(line, &frame) == nil {
					l.bySpace[frame.SpaceID] = append(l.bySpace[frame.SpaceID], frame)
					if frame.Seq >= l.nextSeq[frame.SpaceID] {
						l.nextSeq[frame.SpaceID] = frame.Seq
					}
				}
			}
		}
		if readErr == io.EOF {
			return endsOnLineBoundary, nil
		}
	}
}

// Close closes the underlying ledger file if open.
func (l *DeltaLedger) Close() error {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.file != nil {
		err := l.file.Close()
		l.file = nil
		return err
	}
	return nil
}

// Append assigns the next monotonic sequence number for frame.SpaceID, persists
// the frame to the ledger file (when configured), and indexes it in memory.
func (l *DeltaLedger) Append(frame DeltaFrame) (DeltaFrame, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	seq := l.nextSeq[frame.SpaceID] + 1
	frame.Seq = seq
	if frame.CreatedAtMs == 0 {
		frame.CreatedAtMs = time.Now().UnixMilli()
	}
	if l.file != nil {
		encoded, err := json.Marshal(frame)
		if err != nil {
			return DeltaFrame{}, fmt.Errorf("marshal delta frame: %w", err)
		}
		encoded = append(encoded, '\n')
		if _, err := l.file.Write(encoded); err != nil {
			return DeltaFrame{}, fmt.Errorf("write delta ledger: %w", err)
		}
	}
	l.nextSeq[frame.SpaceID] = seq
	l.bySpace[frame.SpaceID] = append(l.bySpace[frame.SpaceID], frame)
	return frame, nil
}

// ReplaySince returns frames for spaceID with Seq > sinceSeq, bounded by limit
// (capped at MaxReplayBatch). Uses binary search for O(log N + K) replay.
func (l *DeltaLedger) ReplaySince(spaceID string, sinceSeq uint64, limit int) []DeltaFrame {
	if limit <= 0 || limit > MaxReplayBatch {
		limit = MaxReplayBatch
	}
	l.mu.RLock()
	defer l.mu.RUnlock()
	frames := l.bySpace[spaceID]
	if len(frames) == 0 {
		return nil
	}
	idx := sort.Search(len(frames), func(i int) bool {
		return frames[i].Seq > sinceSeq
	})
	if idx >= len(frames) {
		return nil
	}
	end := idx + limit
	if end > len(frames) {
		end = len(frames)
	}
	out := make([]DeltaFrame, end-idx)
	copy(out, frames[idx:end])
	return out
}

// LatestSeq returns the latest sequence number persisted for spaceID.
func (l *DeltaLedger) LatestSeq(spaceID string) uint64 {
	l.mu.RLock()
	defer l.mu.RUnlock()
	return l.nextSeq[spaceID]
}

type broadcastFrame struct {
	frame    DeltaFrame
	sseBytes []byte
}

// DeltaBroker manages sequenced ledger persistence and sub-50ms SSE fan-out
// of zero-knowledge encrypted delta envelopes across active peers.
type DeltaBroker struct {
	ledger *DeltaLedger

	mu          sync.RWMutex
	subscribers map[string]map[uint64]chan broadcastFrame
	nextSubID   uint64

	// OnPublish is an optional in-process observer invoked synchronously with
	// every accepted opaque DeltaFrame (e.g. for local RemoteOwnershipTracker).
	OnPublish func(DeltaFrame)
}

// NewDeltaBroker constructs a DeltaBroker backed by ledger. If ledger is nil,
// an in-memory ledger is created.
func NewDeltaBroker(ledger *DeltaLedger) *DeltaBroker {
	if ledger == nil {
		ledger, _ = OpenDeltaLedger("")
	}
	return &DeltaBroker{
		ledger:      ledger,
		subscribers: make(map[string]map[uint64]chan broadcastFrame),
	}
}

func validBrokerID(id string) bool {
	if id == "" || len(id) > 64 {
		return false
	}
	for i := 0; i < len(id); i++ {
		c := id[i]
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.') {
			return false
		}
	}
	return true
}

// Publish validates size limits and zero-knowledge framing, appends the frame
// to the ledger, and broadcasts it to all live subscribers in the space.
func (b *DeltaBroker) Publish(req PublishDeltaRequest) (DeltaFrame, error) {
	if !validBrokerID(req.SpaceID) {
		return DeltaFrame{}, ErrInvalidSpaceID
	}
	if !validBrokerID(req.DeviceID) {
		return DeltaFrame{}, ErrInvalidDeviceID
	}
	if req.BlobBytes > MaxBinaryBlobBytes {
		return DeltaFrame{}, ErrBinaryBlobExcluded
	}
	raw, err := base64.StdEncoding.DecodeString(req.EnvelopeB64)
	if err != nil || len(raw) == 0 {
		return DeltaFrame{}, ErrInvalidEnvelope
	}
	if len(raw) > MaxDeltaPayloadBytes {
		return DeltaFrame{}, ErrPayloadTooLarge
	}
	frame := DeltaFrame{
		SpaceID:      req.SpaceID,
		DeviceID:     req.DeviceID,
		KeyEpoch:     req.KeyEpoch,
		CreatedAtMs:  time.Now().UnixMilli(),
		SizeBytes:    len(raw),
		EnvelopeB64:  req.EnvelopeB64,
		ScopeDigests: sanitizeHexDigests(req.ScopeDigests),
	}
	stored, err := b.ledger.Append(frame)
	if err != nil {
		return DeltaFrame{}, err
	}
	sseBytes, err := encodeSSEFrame(stored)
	if err != nil {
		return DeltaFrame{}, err
	}
	msg := broadcastFrame{frame: stored, sseBytes: sseBytes}

	b.mu.RLock()
	subs := b.subscribers[stored.SpaceID]
	for _, ch := range subs {
		select {
		case ch <- msg:
		default:
			// Slow consumer will catch up via since=<seq> replay on reconnect.
		}
	}
	observer := b.OnPublish
	b.mu.RUnlock()

	if observer != nil {
		observer(stored)
	}
	return stored, nil
}

// Replay returns missed frames with Seq > sinceSeq.
func (b *DeltaBroker) Replay(spaceID string, sinceSeq uint64, limit int) []DeltaFrame {
	return b.ledger.ReplaySince(spaceID, sinceSeq, limit)
}

// Subscribe registers a live subscriber for spaceID and returns its frame
// channel plus an unsubscribe function.
func (b *DeltaBroker) Subscribe(spaceID string) (<-chan DeltaFrame, func()) {
	rawCh, unsub := b.subscribeRaw(spaceID)
	out := make(chan DeltaFrame, subscriberBufferSize)
	go func() {
		defer close(out)
		for msg := range rawCh {
			out <- msg.frame
		}
	}()
	return out, unsub
}

func (b *DeltaBroker) subscribeRaw(spaceID string) (<-chan broadcastFrame, func()) {
	ch := make(chan broadcastFrame, subscriberBufferSize)
	b.mu.Lock()
	b.nextSubID++
	id := b.nextSubID
	if b.subscribers[spaceID] == nil {
		b.subscribers[spaceID] = make(map[uint64]chan broadcastFrame)
	}
	b.subscribers[spaceID][id] = ch
	b.mu.Unlock()

	unsubscribe := func() {
		b.mu.Lock()
		if subs := b.subscribers[spaceID]; subs != nil {
			if _, ok := subs[id]; ok {
				delete(subs, id)
				close(ch)
			}
			if len(subs) == 0 {
				delete(b.subscribers, spaceID)
			}
		}
		b.mu.Unlock()
	}
	return ch, unsubscribe
}

// Handler returns an http.Handler serving:
//   - POST /v1/spaces/{space_id}/deltas
//   - GET  /v1/spaces/{space_id}/deltas?since=<seq>&limit=<n>
//   - GET  /v1/spaces/{space_id}/deltas/stream?since=<seq>
func (b *DeltaBroker) Handler() http.Handler {
	return http.HandlerFunc(b.serveHTTP)
}

func (b *DeltaBroker) serveHTTP(w http.ResponseWriter, r *http.Request) {
	// Expected paths:
	//   /v1/spaces/{space_id}/deltas
	//   /v1/spaces/{space_id}/deltas/stream
	trimmed := strings.TrimPrefix(r.URL.Path, "/v1/spaces/")
	if trimmed == r.URL.Path {
		http.NotFound(w, r)
		return
	}
	parts := strings.Split(trimmed, "/")
	if len(parts) < 2 || parts[1] != "deltas" {
		http.NotFound(w, r)
		return
	}
	spaceID := parts[0]
	if !validBrokerID(spaceID) {
		writeBrokerError(w, http.StatusBadRequest, "invalid_space_id", ErrInvalidSpaceID.Error())
		return
	}
	if len(parts) == 3 && parts[2] == "stream" && r.Method == http.MethodGet {
		b.handleSSE(w, r, spaceID)
		return
	}
	if len(parts) == 2 {
		switch r.Method {
		case http.MethodPost:
			b.handlePublish(w, r, spaceID)
			return
		case http.MethodGet:
			b.handleReplay(w, r, spaceID)
			return
		}
	}
	writeBrokerError(w, http.StatusMethodNotAllowed, "method_not_allowed", "method not allowed")
}

func (b *DeltaBroker) handlePublish(w http.ResponseWriter, r *http.Request, spaceID string) {
	// Cap raw JSON request body to prevent memory abuse while still allowing
	// a 64KB base64 envelope (~88KB base64) + JSON wrapper.
	const maxHTTPBody = 128 * 1024
	body, err := io.ReadAll(io.LimitReader(r.Body, maxHTTPBody+1))
	if err != nil {
		writeBrokerError(w, http.StatusBadRequest, "read_error", "failed to read request body")
		return
	}
	if len(body) > maxHTTPBody {
		writeBrokerError(w, http.StatusRequestEntityTooLarge, "payload_too_large", ErrPayloadTooLarge.Error())
		return
	}
	var req PublishDeltaRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeBrokerError(w, http.StatusBadRequest, "invalid_json", "malformed JSON request")
		return
	}
	req.SpaceID = spaceID
	frame, err := b.Publish(req)
	if err != nil {
		switch {
		case errors.Is(err, ErrPayloadTooLarge):
			writeBrokerError(w, http.StatusRequestEntityTooLarge, "payload_too_large", err.Error())
		case errors.Is(err, ErrBinaryBlobExcluded):
			writeBrokerError(w, http.StatusRequestEntityTooLarge, "binary_blob_excluded", err.Error())
		default:
			writeBrokerError(w, http.StatusBadRequest, "invalid_request", err.Error())
		}
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusAccepted)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"ok":            true,
		"seq":           frame.Seq,
		"space_id":      frame.SpaceID,
		"device_id":     frame.DeviceID,
		"key_epoch":     frame.KeyEpoch,
		"created_at_ms": frame.CreatedAtMs,
		"size_bytes":    frame.SizeBytes,
	})
}

func (b *DeltaBroker) handleReplay(w http.ResponseWriter, r *http.Request, spaceID string) {
	sinceSeq, _ := strconv.ParseUint(r.URL.Query().Get("since"), 10, 64)
	limit, _ := strconv.Atoi(r.URL.Query().Get("limit"))
	frames := b.Replay(spaceID, sinceSeq, limit)
	if frames == nil {
		frames = []DeltaFrame{}
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(map[string]any{
		"ok":         true,
		"space_id":   spaceID,
		"since_seq":  sinceSeq,
		"latest_seq": b.ledger.LatestSeq(spaceID),
		"frames":     frames,
	})
}

func (b *DeltaBroker) handleSSE(w http.ResponseWriter, r *http.Request, spaceID string) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeBrokerError(w, http.StatusInternalServerError, "streaming_unsupported", "streaming unsupported")
		return
	}
	sinceStr := r.URL.Query().Get("since")
	if sinceStr == "" {
		sinceStr = r.Header.Get("Last-Event-ID")
	}
	sinceSeq, _ := strconv.ParseUint(sinceStr, 10, 64)

	// Subscribe BEFORE replaying so no live frame is missed between replay and stream.
	ch, unsubscribe := b.subscribeRaw(spaceID)
	defer unsubscribe()

	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.Header().Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)

	lastSent := sinceSeq
	replayed := b.Replay(spaceID, sinceSeq, MaxReplayBatch)
	for _, frame := range replayed {
		if err := writeSSEFrame(w, frame); err != nil {
			return
		}
		lastSent = frame.Seq
	}
	flusher.Flush()

	keepalive := time.NewTicker(15 * time.Second)
	defer keepalive.Stop()

	ctx := r.Context()
	for {
		select {
		case <-ctx.Done():
			return
		case <-keepalive.C:
			if _, err := io.WriteString(w, ": keepalive\n\n"); err != nil {
				return
			}
			flusher.Flush()
		case msg, open := <-ch:
			if !open {
				return
			}
			if msg.frame.Seq <= lastSent {
				continue
			}
			if _, err := w.Write(msg.sseBytes); err != nil {
				return
			}
			lastSent = msg.frame.Seq
			flusher.Flush()
		}
	}
}

func encodeSSEFrame(frame DeltaFrame) ([]byte, error) {
	payload, err := json.Marshal(frame)
	if err != nil {
		return nil, err
	}
	var buf strings.Builder
	buf.Grow(len(payload) + 48)
	buf.WriteString("id: ")
	buf.WriteString(strconv.FormatUint(frame.Seq, 10))
	buf.WriteString("\nevent: delta\ndata: ")
	buf.Write(payload)
	buf.WriteString("\n\n")
	return []byte(buf.String()), nil
}

func writeSSEFrame(w io.Writer, frame DeltaFrame) error {
	b, err := encodeSSEFrame(frame)
	if err != nil {
		return err
	}
	_, err = w.Write(b)
	return err
}

func writeBrokerError(w http.ResponseWriter, status int, code, msg string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"ok":    false,
		"code":  code,
		"error": msg,
	})
}

func sanitizeHexDigests(in []string) []string {
	if len(in) == 0 {
		return nil
	}
	out := make([]string, 0, len(in))
	for _, s := range in {
		if len(s) != 64 {
			continue
		}
		valid := true
		for i := 0; i < len(s); i++ {
			c := s[i]
			if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
				valid = false
				break
			}
		}
		if valid {
			out = append(out, s)
		}
	}
	return out
}

// RemoteSymbolEdit captures an active remote peer's edit to a file/symbol set,
// tracked locally so LeaseService can warn or reject conflicting task checkouts
// in real time without the broker ever seeing plaintext.
type RemoteSymbolEdit struct {
	DeviceID  string    `json:"device_id"`
	Handle    string    `json:"handle,omitempty"`
	Lane      string    `json:"lane,omitempty"`
	Path      string    `json:"path"`
	Symbols   []string  `json:"symbols,omitempty"`
	Seq       uint64    `json:"seq"`
	KeyEpoch  uint64    `json:"key_epoch"`
	UpdatedAt time.Time `json:"updated_at"`
}

// RemoteLeaseConflict describes a live remote edit conflicting with a task's planned files.
type RemoteLeaseConflict struct {
	Path              string   `json:"path"`
	DeviceID          string   `json:"device_id"`
	Handle            string   `json:"handle,omitempty"`
	Lane              string   `json:"lane,omitempty"`
	Symbols           []string `json:"symbols,omitempty"`
	Seq               uint64   `json:"seq"`
	UntrustedMetadata bool     `json:"untrusted_metadata"`
}

// RemoteOwnershipTracker tracks live remote symbol/file edits observed via the
// delta stream so LeaseService.Checkout reflects realtime remote ownership.
type RemoteOwnershipTracker struct {
	mu       sync.RWMutex
	ttl      time.Duration
	spaceKey []byte
	repoHash string
	// edits keyed by deviceID -> path -> RemoteSymbolEdit
	edits map[string]map[string]RemoteSymbolEdit
	// opaqueDigests keyed by deviceID -> digest -> RemoteSymbolEdit (for zero-knowledge HMAC matching)
	opaqueDigests map[string]map[string]RemoteSymbolEdit
	now           func() time.Time
}

// NewRemoteOwnershipTracker creates a tracker with the given expiry TTL.
func NewRemoteOwnershipTracker(ttl time.Duration) *RemoteOwnershipTracker {
	if ttl <= 0 {
		ttl = DefaultOwnershipTTL
	}
	return &RemoteOwnershipTracker{
		ttl:           ttl,
		edits:         make(map[string]map[string]RemoteSymbolEdit),
		opaqueDigests: make(map[string]map[string]RemoteSymbolEdit),
		now:           time.Now,
	}
}

// ConfigureSpaceKey sets the local Space key and repo hash used to match opaque
// ScopeDigests on incoming DeltaFrames without exposing plaintext to the broker.
func (t *RemoteOwnershipTracker) ConfigureSpaceKey(spaceKey []byte, repoHash string) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.spaceKey = append([]byte(nil), spaceKey...)
	t.repoHash = repoHash
}

// ScopedPathDigest computes the same HMAC-SHA256 digest used by Waylode presence:
// HMAC(space_key, "gitpulse-file-v1\0" || repo_hash || "\0" || path).
func ScopedPathDigest(spaceKey []byte, repoHash, relPath string) string {
	mac := hmac.New(sha256.New, spaceKey)
	mac.Write([]byte("gitpulse-file-v1\x00"))
	mac.Write([]byte(repoHash))
	mac.Write([]byte("\x00"))
	mac.Write([]byte(relPath))
	return hex.EncodeToString(mac.Sum(nil))
}

// ObserveDeltaFrame ingests an opaque DeltaFrame from the broker into the
// digest index so LeaseService can detect conflicts without plaintext on the wire.
func (t *RemoteOwnershipTracker) ObserveDeltaFrame(frame DeltaFrame) {
	if len(frame.ScopeDigests) == 0 {
		return
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	now := t.now()
	if t.opaqueDigests[frame.DeviceID] == nil {
		t.opaqueDigests[frame.DeviceID] = make(map[string]RemoteSymbolEdit)
	}
	for _, digest := range frame.ScopeDigests {
		t.opaqueDigests[frame.DeviceID][digest] = RemoteSymbolEdit{
			DeviceID:  frame.DeviceID,
			Seq:       frame.Seq,
			KeyEpoch:  frame.KeyEpoch,
			UpdatedAt: now,
		}
	}
}

// RecordRemoteEdit records a locally decrypted remote peer edit (with exact path
// and symbol join keys) from the delta stream.
func (t *RemoteOwnershipTracker) RecordRemoteEdit(edit RemoteSymbolEdit) {
	if edit.DeviceID == "" || edit.Path == "" {
		return
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if edit.UpdatedAt.IsZero() {
		edit.UpdatedAt = t.now()
	}
	if t.edits[edit.DeviceID] == nil {
		t.edits[edit.DeviceID] = make(map[string]RemoteSymbolEdit)
	}
	t.edits[edit.DeviceID][ownershipPathKey(edit.Path)] = edit
}

// ownershipPathKey is the one spelling of a repository-relative path that the
// tracker keys recorded edits by, compares planned paths with, and hashes for
// opaque digests: forward slashes, no empty or "." segments, ".." resolved, no
// trailing slash. "./a/b.go", "a//b.go" and "a/x/../b.go" are all "a/b.go".
//
// It is deliberately not filepath.Clean: these are wire paths, and the answer
// must not depend on the OS this process runs on (on Linux filepath leaves a
// Windows peer's backslashes alone). It is also what the publishing peer
// hashes: Waylode refuses to digest a path holding a backslash or an empty,
// "." or ".." segment, so every path it does digest is already in this form
// and cleaning the planned side can only make digests meet, never part them.
//
// The empty path stays empty: it names no file, and path.Clean would turn it
// into ".".
func ownershipPathKey(p string) string {
	if p == "" {
		return ""
	}
	return slashpath.Clean(strings.ReplaceAll(p, `\`, "/"))
}

// ClearDevice removes all active edits for deviceID (e.g. on lease release or revocation).
func (t *RemoteOwnershipTracker) ClearDevice(deviceID string) {
	t.mu.Lock()
	defer t.mu.Unlock()
	delete(t.edits, deviceID)
	delete(t.opaqueDigests, deviceID)
}

// ConflictsForPaths returns active remote edits from peers other than selfClientID
// that overlap any path in plannedPaths.
func (t *RemoteOwnershipTracker) ConflictsForPaths(selfClientID string, plannedPaths []string) []RemoteLeaseConflict {
	if len(plannedPaths) == 0 {
		return nil
	}
	t.mu.RLock()
	defer t.mu.RUnlock()

	cutoff := t.now().Add(-t.ttl)
	pathSet := make(map[string]struct{}, len(plannedPaths))
	digestToPath := make(map[string]string, len(plannedPaths))
	for _, p := range plannedPaths {
		norm := ownershipPathKey(p)
		if norm == "" {
			continue
		}
		pathSet[norm] = struct{}{}
		if len(t.spaceKey) > 0 && t.repoHash != "" {
			digestToPath[ScopedPathDigest(t.spaceKey, t.repoHash, norm)] = norm
		}
	}

	var conflicts []RemoteLeaseConflict
	seen := make(map[string]struct{})

	for deviceID, byPath := range t.edits {
		if deviceID == selfClientID {
			continue
		}
		for path, edit := range byPath {
			if edit.UpdatedAt.Before(cutoff) {
				continue
			}
			if _, ok := pathSet[path]; !ok {
				continue
			}
			key := deviceID + "\x00" + path
			seen[key] = struct{}{}
			conflicts = append(conflicts, RemoteLeaseConflict{
				Path:              path,
				DeviceID:          edit.DeviceID,
				Handle:            edit.Handle,
				Lane:              edit.Lane,
				Symbols:           append([]string(nil), edit.Symbols...),
				Seq:               edit.Seq,
				UntrustedMetadata: true,
			})
		}
	}

	if len(digestToPath) > 0 {
		for deviceID, byDigest := range t.opaqueDigests {
			if deviceID == selfClientID {
				continue
			}
			for digest, edit := range byDigest {
				if edit.UpdatedAt.Before(cutoff) {
					continue
				}
				path, ok := digestToPath[digest]
				if !ok {
					continue
				}
				key := deviceID + "\x00" + path
				if _, dup := seen[key]; dup {
					continue
				}
				seen[key] = struct{}{}
				conflicts = append(conflicts, RemoteLeaseConflict{
					Path:              path,
					DeviceID:          edit.DeviceID,
					Seq:               edit.Seq,
					UntrustedMetadata: true,
				})
			}
		}
	}

	sort.Slice(conflicts, func(i, j int) bool {
		if conflicts[i].Path != conflicts[j].Path {
			return conflicts[i].Path < conflicts[j].Path
		}
		return conflicts[i].DeviceID < conflicts[j].DeviceID
	})
	return conflicts
}

// ConnectToBroker wires this tracker to observe opaque DeltaFrames published
// through broker in real time.
func (t *RemoteOwnershipTracker) ConnectToBroker(broker *DeltaBroker) {
	if broker == nil {
		return
	}
	broker.mu.Lock()
	prev := broker.OnPublish
	broker.OnPublish = func(frame DeltaFrame) {
		t.ObserveDeltaFrame(frame)
		if prev != nil {
			prev(frame)
		}
	}
	broker.mu.Unlock()
}

// AttachDeltaStream subscribes to broker for spaceID and runs a background
// consumer until ctx is cancelled, keeping the tracker updated from live frames.
func (t *RemoteOwnershipTracker) AttachDeltaStream(ctx context.Context, broker *DeltaBroker, spaceID string) {
	if broker == nil || !validBrokerID(spaceID) {
		return
	}
	ch, unsub := broker.Subscribe(spaceID)
	go func() {
		defer unsub()
		for {
			select {
			case <-ctx.Done():
				return
			case frame, ok := <-ch:
				if !ok {
					return
				}
				t.ObserveDeltaFrame(frame)
			}
		}
	}()
}
