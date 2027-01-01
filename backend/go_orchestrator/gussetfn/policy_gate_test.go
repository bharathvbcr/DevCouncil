//go:build unix && cgo

package gussetfn

import (
	"context"
	"errors"
	"hash/fnv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/gusset"
)

func TestCheckPolicyGate(t *testing.T) {
	if err := CheckPolicyGate(context.Background()); err != nil {
		t.Fatal(err)
	}
	h := fnv.New32a()
	_, _ = h.Write([]byte("jarvis.policy_gate"))
	if h.Sum32() != opcodePolicyGate {
		t.Errorf("opcodePolicyGate = %#x, FNV-1a of its name is %#x", opcodePolicyGate, h.Sum32())
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := CheckPolicyGate(ctx); !errors.Is(err, context.Canceled) {
		t.Errorf("CheckPolicyGate on a cancelled context = %v", err)
	}
}

// Scans share their workers with the floor. Hostile ones, abandoned by their
// callers, once held every worker for seconds, and each verdict timed out.
func TestFloorAnswersBesideHostileScans(t *testing.T) {
	ctx := context.Background()
	commands := []string{
		strings.Repeat("cmd ", 1900) + strings.Repeat("x", 56000),
		strings.Repeat("sudo a ", 9000),
		strings.Repeat("$(", 30000),
		"sudo " + strings.Repeat("find -exec ", 500) + strings.Repeat("x ", 20000),
	}
	var wg sync.WaitGroup
	for i := range 16 {
		wg.Go(func() {
			scan, cancel := context.WithTimeout(ctx, 50*time.Millisecond)
			defer cancel()
			frame := appendField([]byte{policyScanShell}, commands[i%len(commands)])
			out, err := call(gusset.ContextWithOpcode(scan, opcodePolicyGate), frame)
			if err == nil && (len(out) < 2 || out[0] != 1) {
				t.Errorf("command %d was not denied", i%len(commands))
			}
			if poisoned(err) {
				t.Errorf("command %d poisoned the handle: %v", i%len(commands), err)
			}
		})
	}
	wg.Wait()
	if v, err := EvaluateFloor(ctx, floorAsk("Search")); err != nil || v.Decision != FloorDecisionAllow {
		t.Fatalf("floor beside abandoned scans: %+v, %v", v, err)
	}
}
