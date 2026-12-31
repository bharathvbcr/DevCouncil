//go:build unix && cgo

package gussetfn

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"strings"
)

// opcodePolicyGate is component_opcode("jarvis.policy_gate"): 32-bit FNV-1a of
// the name, which is how Jarvis's Rust crate numbers it too.
const opcodePolicyGate uint32 = 0x3dad_e29a

// Operations of the policy gate's frame (rust/gusset-engine/policy-gate).
const (
	policyScanShell  byte = 1
	policyTypeChunks byte = 2
)

// CheckPolicyGate proves that the jarvis.policy_gate opcode is registered in
// the linked archive and answers: it denies a destructive command and one it
// cannot read, passes a harmless one, splits text without breaking a glyph,
// and refuses a malformed frame without poisoning the handle.
func CheckPolicyGate(ctx context.Context) error {
	ask := func(op byte, text string) ([]byte, error) {
		return floorCall(ctx, opcodePolicyGate, appendField([]byte{op}, text))
	}
	for _, c := range []struct {
		command            string
		denied, failClosed byte
	}{
		{"echo hello", 0, 0},
		{"rm -rf /", 1, 0},
		{"echo hi & sudo rm -fr /*", 1, 0},
		{"$X -rf /", 1, 1},
	} {
		out, err := ask(policyScanShell, c.command)
		if err != nil {
			return fmt.Errorf("policy gate scan of %q: %w", c.command, err)
		}
		if c.denied == 0 {
			if len(out) != 1 || out[0] != 0 {
				return fmt.Errorf("policy gate denied %q", c.command)
			}
			continue
		}
		if len(out) < 2 || out[0] != 1 || out[1] != c.failClosed {
			return fmt.Errorf("policy gate did not deny %q as expected", c.command)
		}
		if reason, rest, err := takeField(out[2:]); err != nil || reason == "" || len(rest) != 0 {
			return fmt.Errorf("policy gate denied %q with a malformed reason", c.command)
		}
	}

	// 19 letters and a flag of 4 UTF-16 units: the flag starts a new chunk.
	letters, flag := strings.Repeat("a", 19), "\U0001F1FA\U0001F1F8"
	out, err := ask(policyTypeChunks, letters+flag)
	if err != nil {
		return fmt.Errorf("policy gate typing chunks: %w", err)
	}
	want := appendField(appendField(binary.LittleEndian.AppendUint32(nil, 2), letters), flag)
	if string(out) != string(want) {
		return errors.New("policy gate split text at the wrong place")
	}

	_, err = floorCall(ctx, opcodePolicyGate, []byte{policyScanShell, 9, 0, 0, 0, 'x'})
	switch {
	case err == nil:
		return errors.New("policy gate answered a truncated frame")
	case poisoned(err):
		return fmt.Errorf("a refused policy gate frame poisoned the handle: %w", err)
	case ctx.Err() != nil:
		return ctx.Err()
	case errors.Is(err, context.DeadlineExceeded):
		return err
	}
	return nil
}
