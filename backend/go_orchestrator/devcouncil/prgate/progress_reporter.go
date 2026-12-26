package prgate

import (
	"context"
	"fmt"
	"slices"
	"sync"
	"time"
)

const (
	defaultProgressMinInterval  = 2 * time.Second
	defaultProgressWriteTimeout = 10 * time.Second
)

// ProgressSink publishes one progress state, normally by editing a comment.
type ProgressSink func(ctx context.Context, s ProgressState) error

// ReporterOptions tunes a ProgressReporter. Zero values take the defaults.
type ReporterOptions struct {
	MinInterval  time.Duration // shortest gap between two writes; default 2s
	WriteTimeout time.Duration // longest one write, or Close, may take; default 10s
	OnError      func(error)   // told about failed writes; must not block
}

// ProgressReporter publishes progress from its own goroutine, so a slow or
// broken GitHub cannot slow the review or change its result. All methods are
// safe on a nil reporter.
type ProgressReporter struct {
	ctx    context.Context
	cancel context.CancelFunc
	sink   ProgressSink
	opts   ReporterOptions

	wake chan struct{} // capacity 1: "there is something newer to write"
	stop chan struct{} // closed by the first Close
	done chan struct{} // closed when the goroutine has returned

	mu     sync.Mutex
	state  ProgressState
	closed bool
}

// NewProgressReporter starts a reporter and publishes initial as its first
// write. It returns nil, which is a working no-op, when progress is off or
// there is no sink. The caller must Close it before writing the final result.
func NewProgressReporter(ctx context.Context, initial ProgressState, sink ProgressSink, opts ReporterOptions) *ProgressReporter {
	if sink == nil || initial.Style == ProgressOff {
		return nil
	}
	if opts.MinInterval <= 0 {
		opts.MinInterval = defaultProgressMinInterval
	}
	if opts.WriteTimeout <= 0 {
		opts.WriteTimeout = defaultProgressWriteTimeout
	}
	initial.Plan = slices.Clone(initial.Plan)
	runCtx, cancel := context.WithCancel(ctx)
	r := &ProgressReporter{
		ctx:    runCtx,
		cancel: cancel,
		sink:   sink,
		opts:   opts,
		wake:   make(chan struct{}, 1),
		stop:   make(chan struct{}),
		done:   make(chan struct{}),
		state:  initial,
	}
	r.signal()
	go r.run()
	return r
}

// Stage moves to a later stage of the plan. A stage that is not in the plan, or
// is not after the current one, is ignored, so late events cannot rewind it.
func (r *ProgressReporter) Stage(s ProgressStage) {
	if r == nil {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	next := slices.Index(r.state.Plan, s)
	if r.closed || next < 0 || next <= slices.Index(r.state.Plan, r.state.Current) {
		return
	}
	r.state.Current = s
	r.signal()
}

// Agent records how far the agent review has got. Out-of-range values are
// ignored. It shows only while the current stage is StageAgent.
func (r *ProgressReporter) Agent(p AgentProgress) {
	if r == nil || p.Validate() != nil {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed || r.state.Agent == p {
		return
	}
	r.state.Agent = p
	if r.state.Current == StageAgent {
		r.signal()
	}
}

// Close refuses new writes, drops any that have not started, and waits for the
// one in flight. It waits rather than cancels because GitHub may still apply a
// cancelled edit, after the final result. Past WriteTimeout, or when ctx ends,
// it cancels that write and returns shortly after. Safe to call more than once.
func (r *ProgressReporter) Close(ctx context.Context) {
	if r == nil {
		return
	}
	r.mu.Lock()
	if !r.closed {
		r.closed = true
		close(r.stop)
	}
	r.mu.Unlock()

	// The grace for a cancelled write to return is part of the same bound.
	grace := r.opts.WriteTimeout / 20
	limit := time.NewTimer(r.opts.WriteTimeout - grace)
	defer limit.Stop()
	select {
	case <-r.done:
	case <-limit.C:
	case <-ctx.Done():
	}
	r.cancel()
	// A sink that ignores its context cannot be stopped, only abandoned.
	last := time.NewTimer(grace)
	defer last.Stop()
	select {
	case <-r.done:
	case <-last.C:
	}
}

// signal never blocks: one pending wake-up already covers every newer state.
func (r *ProgressReporter) signal() {
	select {
	case r.wake <- struct{}{}:
	default:
	}
}

func (r *ProgressReporter) run() {
	defer close(r.done)
	gap := time.NewTimer(0)
	defer gap.Stop()
	for {
		// Wait for the gap first, then for news, so what gets written is the
		// latest state and not the one that was current when the gap began.
		select {
		case <-gap.C:
		case <-r.stop:
			return
		case <-r.ctx.Done():
			return
		}
		select {
		case <-r.wake:
		case <-r.stop:
			return
		case <-r.ctx.Done():
			return
		}
		s, ok := r.take()
		if !ok {
			return
		}
		if err := r.write(s); err != nil {
			r.report(err)
		}
		gap.Reset(r.opts.MinInterval)
	}
}

// take returns the state to write, or false once Close has begun: the wake-up
// may have been picked up just before it.
func (r *ProgressReporter) take() (ProgressState, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed || r.ctx.Err() != nil {
		return ProgressState{}, false
	}
	s := r.state
	s.Plan = slices.Clone(s.Plan)
	return s, true
}

func (r *ProgressReporter) write(s ProgressState) (err error) {
	defer func() {
		if p := recover(); p != nil {
			err = fmt.Errorf("progress write panicked: %v", p)
		}
	}()
	ctx, cancel := context.WithTimeout(r.ctx, r.opts.WriteTimeout)
	defer cancel()
	return r.sink(ctx, s)
}

func (r *ProgressReporter) report(err error) {
	if r.opts.OnError == nil {
		return
	}
	defer func() { _ = recover() }()
	r.opts.OnError(err)
}
