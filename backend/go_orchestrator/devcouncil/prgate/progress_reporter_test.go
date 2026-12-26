package prgate

import (
	"context"
	"errors"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

// These tests run in synctest bubbles: time is fake, so they are exact and need
// no real sleeps.

type progressRecorder struct {
	mu     sync.Mutex
	states []ProgressState
	at     []time.Time
}

func (r *progressRecorder) sink(_ context.Context, s ProgressState) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.states = append(r.states, s)
	r.at = append(r.at, time.Now())
	return nil
}

func (r *progressRecorder) stages() []ProgressStage {
	r.mu.Lock()
	defer r.mu.Unlock()
	var out []ProgressStage
	for _, s := range r.states {
		out = append(out, s.Current)
	}
	return out
}

func startState() ProgressState {
	s := workingState()
	s.Current = StagePrepare
	return s
}

func TestProgressReporterLatestStateWinsAndWritesAreSpaced(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var rec progressRecorder
		r := NewProgressReporter(t.Context(), startState(), rec.sink, ReporterOptions{})
		synctest.Wait()
		r.Stage(StageRigor)
		r.Stage(StageMap)
		r.Stage(StageEvaluate)
		time.Sleep(time.Minute)
		r.Close(t.Context())

		if got, want := rec.stages(), []ProgressStage{StagePrepare, StageEvaluate}; !slices.Equal(got, want) {
			t.Fatalf("stages written = %v, want %v", got, want)
		}
		if gap := rec.at[1].Sub(rec.at[0]); gap != 2*time.Second {
			t.Errorf("gap between writes = %s, want the 2s default", gap)
		}
	})
}

func TestProgressReporterNeverGoesBack(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var rec progressRecorder
		r := NewProgressReporter(t.Context(), startState(), rec.sink, ReporterOptions{})
		synctest.Wait() // or the first write may or may not see StageMap already
		for _, s := range []ProgressStage{StageMap, StageRigor, StagePrepare, StageMap, StageDuplicates, "bogus", StageAgent} {
			r.Stage(s)
			time.Sleep(10 * time.Second)
		}
		r.Close(t.Context())
		if got, want := rec.stages(), []ProgressStage{StagePrepare, StageMap, StageAgent}; !slices.Equal(got, want) {
			t.Fatalf("stages written = %v, want %v", got, want)
		}
	})
}

func TestProgressReporterAgentProgress(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var rec progressRecorder
		r := NewProgressReporter(t.Context(), startState(), rec.sink, ReporterOptions{})
		time.Sleep(10 * time.Second)
		one := AgentProgress{Phase: AgentPhaseReviewing, ReviewersTotal: 2}
		r.Agent(one) // not shown yet, so not worth a write
		time.Sleep(10 * time.Second)
		if n := len(rec.stages()); n != 1 {
			t.Fatalf("%d writes, want 1", n)
		}
		r.Stage(StageAgent)
		time.Sleep(10 * time.Second)
		r.Agent(one)                                     // unchanged
		r.Agent(AgentProgress{Phase: "x"})               // invalid
		r.Agent(AgentProgress{FindingsSoFar: 1_000_000}) // invalid
		r.Agent(AgentProgress{ReviewersDone: 2})         // invalid
		time.Sleep(10 * time.Second)
		two := AgentProgress{Phase: AgentPhaseReviewing, ReviewersDone: 1, ReviewersTotal: 2, FindingsSoFar: 4}
		r.Agent(two)
		time.Sleep(10 * time.Second)
		r.Close(t.Context())
		if len(rec.states) != 3 || rec.states[1].Agent != one || rec.states[2].Agent != two {
			t.Fatalf("states = %+v", rec.states)
		}
	})
}

func TestProgressReporterDoesNotShareItsPlan(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		initial := startState()
		initial.Plan = slices.Clone(initial.Plan)
		var rec progressRecorder
		r := NewProgressReporter(t.Context(), initial, func(ctx context.Context, s ProgressState) error {
			defer clear(s.Plan)
			s2 := s
			s2.Plan = slices.Clone(s.Plan)
			return rec.sink(ctx, s2)
		}, ReporterOptions{})
		clear(initial.Plan)
		time.Sleep(10 * time.Second)
		r.Stage(StageMap)
		time.Sleep(10 * time.Second)
		r.Close(t.Context())
		for _, s := range rec.states {
			if !slices.Equal(s.Plan, testProgressPlan) {
				t.Errorf("plan = %v", s.Plan)
			}
		}
	})
}

func TestProgressReporterCloseWaitsForTheWriteInFlight(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var finished atomic.Int32
		r := NewProgressReporter(t.Context(), startState(), func(ctx context.Context, _ ProgressState) error {
			time.Sleep(3 * time.Second)
			if ctx.Err() != nil {
				t.Error("the write in flight was cancelled")
			}
			finished.Add(1)
			return nil
		}, ReporterOptions{})
		synctest.Wait()
		r.Stage(StageMap) // never started, so dropped
		start := time.Now()
		var wg sync.WaitGroup
		for range 3 {
			wg.Go(func() { r.Close(t.Context()) })
		}
		wg.Wait()
		if took := time.Since(start); took != 3*time.Second || finished.Load() != 1 {
			t.Errorf("Close took %s with %d writes finished, want 3s and 1", took, finished.Load())
		}
		r.Stage(StageAgent)
		r.Agent(AgentProgress{Phase: AgentPhaseScope})
		r.Close(t.Context())
		time.Sleep(time.Hour)
		if finished.Load() != 1 {
			t.Error("a write followed Close")
		}
	})
}

func TestProgressReporterCloseBeforeFirstWrite(t *testing.T) {
	// Not in a bubble: the race between starting and closing is the point.
	for range 200 {
		var closed atomic.Bool
		r := NewProgressReporter(t.Context(), startState(), func(context.Context, ProgressState) error {
			if closed.Load() {
				t.Error("write after Close returned")
			}
			return nil
		}, ReporterOptions{MinInterval: time.Nanosecond})
		go r.Stage(StageMap)
		r.Close(t.Context())
		closed.Store(true)
	}
}

func TestProgressReporterCloseIsBounded(t *testing.T) {
	t.Run("sink that honours its context", func(t *testing.T) {
		synctest.Test(t, func(t *testing.T) {
			var gotErr error
			r := NewProgressReporter(t.Context(), startState(), func(ctx context.Context, _ ProgressState) error {
				<-ctx.Done()
				return ctx.Err()
			}, ReporterOptions{OnError: func(err error) { gotErr = err }})
			synctest.Wait()
			start := time.Now()
			r.Close(t.Context())
			if took := time.Since(start); took > 10*time.Second {
				t.Errorf("Close took %s", took)
			}
			if !errors.Is(gotErr, context.Canceled) {
				t.Errorf("OnError got %v", gotErr)
			}
		})
	})
	t.Run("sink that ignores its context", func(t *testing.T) {
		synctest.Test(t, func(t *testing.T) {
			release := make(chan struct{})
			r := NewProgressReporter(t.Context(), startState(), func(context.Context, ProgressState) error {
				<-release
				return nil
			}, ReporterOptions{})
			synctest.Wait()
			start := time.Now()
			r.Close(t.Context())
			if took := time.Since(start); took != 10*time.Second {
				t.Errorf("Close took %s, want 10s", took)
			}
			close(release)
		})
	})
	t.Run("caller's context ends first", func(t *testing.T) {
		synctest.Test(t, func(t *testing.T) {
			r := NewProgressReporter(t.Context(), startState(), func(ctx context.Context, _ ProgressState) error {
				<-ctx.Done()
				return ctx.Err()
			}, ReporterOptions{})
			synctest.Wait()
			ctx, cancel := context.WithTimeout(t.Context(), time.Second)
			defer cancel()
			start := time.Now()
			r.Close(ctx)
			if took := time.Since(start); took != time.Second {
				t.Errorf("Close took %s, want 1s", took)
			}
		})
	})
}

func TestProgressReporterSurvivesFailures(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var errs []error
		calls := 0
		r := NewProgressReporter(t.Context(), startState(), func(ctx context.Context, _ ProgressState) error {
			calls++
			switch calls {
			case 1:
				return errors.New("HTTP 500")
			case 2:
				panic("boom")
			case 3:
				<-ctx.Done() // the write timeout
				return ctx.Err()
			}
			return nil
		}, ReporterOptions{OnError: func(err error) {
			errs = append(errs, err)
			panic("a panicking logger must not matter either")
		}})
		for _, s := range []ProgressStage{StageRigor, StageMap, StageEvaluate} {
			time.Sleep(20 * time.Second)
			r.Stage(s)
		}
		time.Sleep(20 * time.Second)
		r.Close(t.Context())
		if calls != 4 || len(errs) != 3 || !strings.Contains(errs[1].Error(), "boom") || !errors.Is(errs[2], context.DeadlineExceeded) {
			t.Fatalf("calls = %d, errors = %v", calls, errs)
		}
	})
}

func TestProgressReporterStopsWithItsContext(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithCancel(t.Context())
		var rec progressRecorder
		r := NewProgressReporter(ctx, startState(), rec.sink, ReporterOptions{})
		synctest.Wait()
		cancel()
		r.Stage(StageMap)
		time.Sleep(time.Minute)
		if n := len(rec.stages()); n != 1 {
			t.Errorf("%d writes, want 1", n)
		}
		start := time.Now()
		r.Close(t.Context())
		if took := time.Since(start); took != 0 {
			t.Errorf("Close took %s", took)
		}
	})
}

func TestNilProgressReporter(t *testing.T) {
	off := startState()
	off.Style = ProgressOff
	sink := func(context.Context, ProgressState) error { t.Error("write"); return nil }
	for _, r := range []*ProgressReporter{
		nil,
		NewProgressReporter(t.Context(), off, sink, ReporterOptions{}),
		NewProgressReporter(t.Context(), startState(), nil, ReporterOptions{}),
	} {
		if r != nil {
			t.Fatal("want a nil reporter")
		}
		r.Stage(StageMap)
		r.Agent(AgentProgress{})
		r.Close(t.Context())
	}
}
