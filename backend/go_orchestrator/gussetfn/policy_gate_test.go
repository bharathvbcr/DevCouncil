//go:build unix && cgo

package gussetfn

import (
	"context"
	"errors"
	"hash/fnv"
	"testing"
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
