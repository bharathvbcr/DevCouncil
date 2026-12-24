package durablelog

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"log/slog"
	"os"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"
)

// Logger is an open durable log. The zero value is not usable; Open always
// returns a non-nil Logger, a disabled one when logging is off or failed to
// start, so callers never branch on it.
type Logger struct {
	enabled bool
	level   slog.Level
	opts    Options
	product string
	mode    string

	mu      sync.RWMutex // guards closed and ch against a send after close
	closed  bool
	ch      chan string
	done    chan struct{}
	dropped atomic.Uint64
	outcome atomic.Value // string

	sink     *sink
	reported uint64 // writer goroutine only
	errOnce  sync.Once
	closeMu  sync.Once
	dir      string
}

// Open starts a durable log. It returns a disabled, discarding Logger (and a
// nil error) when the DisableEnv variable turns logging off, when no directory
// can be resolved without an explicit one under "go test", or when no home
// directory exists; an unusable DirEnv (relative path) is an error, again with
// a disabled Logger. The directory is created lazily by the writer.
func Open(opts Options) (*Logger, error) {
	l := &Logger{opts: opts, product: opts.Product, mode: opts.Mode, level: parseLevel(opts.getenv(opts.LevelEnv))}
	if l.product == "" {
		l.product = opts.Stem
	}
	l.outcome.Store("ok")
	if opts.Stem == "" {
		return l, fmt.Errorf("durablelog: Options.Stem is required")
	}
	if disabledValue(opts.getenv(opts.DisableEnv)) {
		return l, nil
	}
	if opts.Dir == "" && opts.getenv(opts.DirEnv) == "" && testing.Testing() {
		return l, nil // tests never write to the real user directory
	}
	dir, err := ResolveDir(opts)
	if err != nil {
		return l, err
	}
	l.dir = dir
	l.enabled = true
	q := opts.QueueSize
	if q <= 0 {
		q = defaultQueue
	}
	l.ch = make(chan string, q)
	l.done = make(chan struct{})
	l.sink = &sink{dir: dir, stem: opts.Stem, now: opts.now, maxBytes: opts.maxFile(), header: l.startMarker()}
	if !opts.Lazy {
		l.ch <- "" // forces the file and the start marker into existence
	}
	go l.run()
	if opts.Prune {
		owned := opts.OwnedStems
		if len(owned) == 0 {
			owned = []string{opts.Stem}
		}
		go func() {
			sum, err := Prune(dir, owned, opts.now(), opts.policy())
			lg := l.Slog().With("target", "durablelog")
			if err != nil {
				lg.Warn("prune failed", "err", err.Error())
			} else if len(sum.Removed) > 0 {
				lg.Info("pruned old logs", "removed", len(sum.Removed), "bytes", sum.RemovedBytes)
			}
		}()
	}
	return l, nil
}

func isAbs(p string) bool {
	return strings.HasPrefix(p, "/") || (len(p) > 2 && p[1] == ':' && (p[2] == '\\' || p[2] == '/')) || strings.HasPrefix(p, `\\`)
}

// Enabled reports whether records are being written.
func (l *Logger) Enabled() bool { return l.enabled }

// Dir is the log directory, or "" for a disabled Logger.
func (l *Logger) Dir() string { return l.dir }

// Dropped is how many records were discarded because the queue was full or a
// write failed.
func (l *Logger) Dropped() uint64 { return l.dropped.Load() }

// SetOutcome records how the session ended, for the end marker (default "ok").
func (l *Logger) SetOutcome(s string) { l.outcome.Store(s) }

func (l *Logger) stamp(t time.Time) string { return t.UTC().Format("2006-01-02T15:04:05.000Z") }

func (l *Logger) startMarker() string {
	now := l.opts.now()
	return fmt.Sprintf("--- %s %s start pid %d at %s (v%s, %s %s) ---\n", l.product, l.mode, os.Getpid(), l.stamp(now), l.opts.Version, runtime.GOOS, runtime.GOARCH)
}

func (l *Logger) endMarker(outcome string) string {
	return fmt.Sprintf("--- %s %s end pid %d at %s (outcome %s) ---\n", l.product, l.mode, os.Getpid(), l.stamp(l.opts.now()), outcome)
}

// enqueue never blocks: a full queue drops and counts.
func (l *Logger) enqueue(line string) {
	l.mu.RLock()
	defer l.mu.RUnlock()
	if l.closed {
		l.dropped.Add(1)
		return
	}
	select {
	case l.ch <- line:
	default:
		l.dropped.Add(1)
	}
}

func (l *Logger) fail(err error) {
	l.dropped.Add(1)
	l.errOnce.Do(func() {
		if l.opts.OnError != nil {
			l.opts.OnError(err)
		}
	})
}

func (l *Logger) summarize() {
	d := l.dropped.Load()
	if d > l.reported && l.sink.opened {
		line := fmt.Sprintf("%s WARN [durablelog] dropped %d log records (queue full or write failed)\n", l.stamp(l.opts.now()), d-l.reported)
		if err := l.sink.append(line); err == nil {
			l.reported = d
		}
	}
}

func (l *Logger) run() {
	defer close(l.done)
	for line := range l.ch {
		if line == "" { // open-now request
			if err := l.sink.append(""); err != nil {
				l.fail(err)
			}
			continue
		}
		if err := l.sink.append(line); err != nil {
			l.sink.closeFile()
			l.fail(err)
		}
		if len(l.ch) == 0 {
			l.summarize()
		}
	}
	if l.sink.opened {
		l.summarize()
		if err := l.sink.append(l.endMarker(l.outcome.Load().(string))); err != nil {
			l.fail(err)
		}
	}
	l.sink.closeFile()
}

// Close stops accepting records, drains the queue and writes the end marker,
// waiting no longer than ctx allows. It is idempotent and safe on a disabled
// Logger. A flush cut short by ctx loses only what had not been written.
func (l *Logger) Close(ctx context.Context) {
	if !l.enabled {
		return
	}
	l.closeMu.Do(func() {
		l.mu.Lock()
		l.closed = true
		close(l.ch)
		l.mu.Unlock()
	})
	select {
	case <-l.done:
	case <-ctx.Done():
	}
}

// Slog is a *slog.Logger over Handler whose default target is the mode.
func (l *Logger) Slog() *slog.Logger { return slog.New(l.Handler()) }

// Handler is the slog.Handler. The attribute "target" names the bracketed
// component of a record (default: the Options.Mode).
func (l *Logger) Handler() slog.Handler {
	if !l.enabled {
		return discardHandler{}
	}
	return &handler{l: l, target: l.mode}
}

type discardHandler struct{}

func (discardHandler) Enabled(context.Context, slog.Level) bool  { return false }
func (discardHandler) Handle(context.Context, slog.Record) error { return nil }
func (h discardHandler) WithAttrs([]slog.Attr) slog.Handler      { return h }
func (h discardHandler) WithGroup(string) slog.Handler           { return h }

type handler struct {
	l      *Logger
	target string
	attrs  []slog.Attr // already group-qualified
	groups []string
}

func (h *handler) Enabled(_ context.Context, lv slog.Level) bool { return lv >= h.l.level }

func (h *handler) WithAttrs(as []slog.Attr) slog.Handler {
	n := *h
	n.attrs = append(append([]slog.Attr(nil), h.attrs...), qualify(h.groups, as)...)
	return &n
}

func (h *handler) WithGroup(name string) slog.Handler {
	if name == "" {
		return h
	}
	n := *h
	n.groups = append(append([]string(nil), h.groups...), name)
	return &n
}

func qualify(groups []string, as []slog.Attr) []slog.Attr {
	if len(groups) == 0 {
		return as
	}
	prefix := strings.Join(groups, ".") + "."
	out := make([]slog.Attr, len(as))
	for i, a := range as {
		a.Key = prefix + a.Key
		out[i] = a
	}
	return out
}

func (h *handler) Handle(_ context.Context, r slog.Record) error {
	target := h.target
	var b strings.Builder
	b.WriteString(oneLine(r.Message))
	emit := func(a slog.Attr) {
		a.Value = a.Value.Resolve()
		if a.Equal(slog.Attr{}) {
			return
		}
		if a.Key == "target" {
			target = a.Value.String()
			return
		}
		b.WriteByte(' ')
		b.WriteString(oneLine(a.Key))
		b.WriteByte('=')
		// Before quoting, which escapes the quotes the rules find a value by. The
		// pass over the whole record then covers values their key gives away.
		b.WriteString(quoteValue(Redact(valueString(a.Value))))
	}
	for _, a := range h.attrs {
		emit(a)
	}
	r.Attrs(func(a slog.Attr) bool { emit(qualify(h.groups, []slog.Attr{a})[0]); return true })
	body := Redact(b.String())
	if len(body) > maxLineBytes {
		cut := maxLineBytes
		for cut > 0 && !utf8.RuneStart(body[cut]) {
			cut--
		}
		body = body[:cut] + "…[truncated " + strconv.Itoa(len(body)-cut) + " bytes]"
	}
	h.l.enqueue(h.l.stamp(h.l.opts.now()) + " " + levelName(r.Level) + " [" + oneLine(target) + "] " + body + "\n")
	return nil
}

func levelName(l slog.Level) string {
	switch {
	case l < slog.LevelInfo:
		return "DEBUG"
	case l < slog.LevelWarn:
		return "INFO"
	case l < slog.LevelError:
		return "WARN"
	}
	return "ERROR"
}

func valueString(v slog.Value) string {
	if v.Kind() == slog.KindAny {
		if e, ok := v.Any().(error); ok {
			return e.Error()
		}
	}
	return v.String()
}

// oneLine keeps a record to one line: newlines and carriage returns become
// their escapes.
func oneLine(s string) string {
	if !strings.ContainsAny(s, "\r\n") {
		return s
	}
	return strings.NewReplacer("\r\n", `\n`, "\n", `\n`, "\r", `\r`).Replace(s)
}

func quoteValue(s string) string {
	if s == "" {
		return `""`
	}
	for _, r := range s {
		if r <= ' ' || r == '"' || r == '=' || r == 0x7f || r == utf8.RuneError {
			return strconv.Quote(s)
		}
	}
	return s
}

// StderrWriter returns an io.Writer that turns what is written to it into
// WARN records under target, one per non-empty line. Wrap a process's stderr
// with it (io.MultiWriter style) so diagnostics are kept where the host
// discards stderr. It never fails and never blocks.
func (l *Logger) StderrWriter(target string) io.Writer {
	return &lineWriter{lg: l.Slog().With("target", target)}
}

type lineWriter struct {
	mu  sync.Mutex
	lg  *slog.Logger
	buf []byte
}

func (w *lineWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.buf = append(w.buf, p...)
	for {
		i := bytes.IndexByte(w.buf, '\n')
		if i < 0 {
			break
		}
		if line := strings.TrimRight(string(w.buf[:i]), "\r"); strings.TrimSpace(line) != "" {
			w.lg.Warn(line)
		}
		w.buf = w.buf[i+1:]
	}
	if len(w.buf) > maxLineBytes {
		w.lg.Warn(string(w.buf))
		w.buf = nil
	}
	return len(p), nil
}
