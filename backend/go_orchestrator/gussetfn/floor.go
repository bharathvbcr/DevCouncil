//go:build unix && cgo

package gussetfn

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/gusset"
)

// Opcodes of the floor in the umbrella.
const (
	opcodeFloorEvaluate      uint32 = 4
	opcodeFloorValidateRisk  uint32 = 5
	opcodeFloorRedactAuth    uint32 = 6
	opcodeFloorSelfTestPanic uint32 = 0x7fff_0002
)

// Bounds and bytes of floor-safety's frame.rs.
const (
	floorVersion       byte = 1
	floorConfirm       byte = 1
	floorUnasked       byte = 2
	floorAllow         byte = 3
	floorValid         byte = 1
	maxFloorField           = 4096
	maxFloorCategory        = 256
	maxFloorCategories      = 64
	maxFloorHeader          = 64 << 10
)

// floorTimeout bounds a floor call whose context has no earlier deadline. The
// caller is a run waiting at a gate, and no answer is an answer: ask a person.
const floorTimeout = 2 * time.Second

// floorCall sends one frame. It never outlives floorTimeout.
func floorCall(ctx context.Context, opcode uint32, frame []byte) ([]byte, error) {
	if ctx == nil {
		return nil, errors.New("gusset: nil context")
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, floorTimeout)
	defer cancel()
	out, err := call(gusset.ContextWithOpcode(ctx, opcode), frame)
	if err != nil {
		return nil, err
	}
	// An answer that raced a cancellation belongs to a run that is stopping.
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return out, nil
}

// EvaluateFloor answers whether an unattended run may take one action.
//
// Every error comes with a FloorDecisionConfirm verdict of code FAIL_CLOSED,
// so a caller that reads the verdict first still asks a person. A malformed,
// oversized or out-of-range request, a panic in the engine, a timeout, and an
// answer that is not one this package knows are all errors.
func EvaluateFloor(ctx context.Context, req FloorRequest) (FloorVerdict, error) {
	frame, err := encodeFloor(req)
	if err != nil {
		return failClosed(), err
	}
	out, err := floorCall(ctx, opcodeFloorEvaluate, frame)
	if err != nil {
		return failClosed(), err
	}
	v, err := decodeFloor(out)
	if err == nil {
		err = refuteAllow(req, v)
	}
	if err != nil {
		return failClosed(), err
	}
	return v, nil
}

func encodeFloor(req FloorRequest) ([]byte, error) {
	frame := []byte{floorVersion, 0}
	if req.Unasked {
		frame[1] = 1
	}
	frame = binary.LittleEndian.AppendUint64(frame, math.Float64bits(req.RiskScore))
	frame = binary.LittleEndian.AppendUint64(frame, math.Float64bits(req.RiskThreshold))
	for _, f := range []struct{ what, text string }{
		{"gate profile", req.GateProfile},
		{"action kind", req.ActionKind},
		{"effect", req.Effect},
		{"target name", req.TargetName},
		{"target role", req.TargetRole},
		{"reason", req.Reason},
	} {
		if len(f.text) > maxFloorField {
			return nil, fmt.Errorf("floor: %s exceeds %d bytes", f.what, maxFloorField)
		}
		frame = appendField(frame, f.text)
	}
	if len(req.FloorCategories) > maxFloorCategories {
		return nil, fmt.Errorf("floor: more than %d floor categories", maxFloorCategories)
	}
	frame = binary.LittleEndian.AppendUint32(frame, uint32(len(req.FloorCategories)))
	for _, c := range req.FloorCategories {
		if len(c) > maxFloorCategory {
			return nil, fmt.Errorf("floor: a floor category exceeds %d bytes", maxFloorCategory)
		}
		frame = appendField(frame, c)
	}
	return frame, nil
}

var errFloorAnswer = errors.New("floor: the engine's answer is malformed")

// takeField reads one `u32le length | UTF-8` field and returns what follows it.
func takeField(b []byte) (text string, rest []byte, err error) {
	if len(b) < 4 {
		return "", nil, errFloorAnswer
	}
	n := uint64(binary.LittleEndian.Uint32(b))
	b = b[4:]
	if n > uint64(len(b)) || !utf8.Valid(b[:n]) {
		return "", nil, errFloorAnswer
	}
	return string(b[:n]), b[n:], nil
}

// decodeFloor reads a verdict frame. An unknown version or decision byte, a
// byte too few or too many, and a code that does not belong to its decision
// are errors.
func decodeFloor(b []byte) (FloorVerdict, error) {
	if len(b) < 2 || b[0] != floorVersion {
		return FloorVerdict{}, errFloorAnswer
	}
	var v FloorVerdict
	switch b[1] {
	case floorAllow:
		v.Decision = FloorDecisionAllow
	case floorUnasked:
		v.Decision = FloorDecisionFloorUnasked
	case floorConfirm:
		v.Decision = FloorDecisionConfirm
	default:
		return FloorVerdict{}, errFloorAnswer
	}
	rest := b[2:]
	for _, dst := range []*string{&v.Code, &v.Category, &v.Reason} {
		var err error
		if *dst, rest, err = takeField(rest); err != nil {
			return FloorVerdict{}, err
		}
	}
	if len(rest) != 0 {
		return FloorVerdict{}, errFloorAnswer
	}
	ok := false
	switch v.Decision {
	case FloorDecisionAllow:
		ok = v.Code == "" && v.Category == ""
	case FloorDecisionFloorUnasked:
		ok = v.Code == FloorCodeUnasked && v.Category == ""
	case FloorDecisionConfirm:
		ok = v.Code != "" && (v.Category != "") == (v.Code == FloorCodeProtected)
	}
	if !ok {
		return FloorVerdict{}, errFloorAnswer
	}
	return v, nil
}

// refuteAllow rejects an allow that the request's plain fields rule out,
// whatever the engine said. It is the one check that does not depend on the
// archive this binary happens to link.
func refuteAllow(req FloorRequest, v FloorVerdict) error {
	if v.Decision != FloorDecisionAllow {
		return nil
	}
	// Written so that NaN is not below the threshold.
	below := req.RiskScore >= 0 && req.RiskScore < req.RiskThreshold && req.RiskThreshold <= 1
	if req.GateProfile != "floor" || req.Unasked || !below {
		return errors.New("floor: the engine allowed an action the request rules out")
	}
	return nil
}

// ValidateRiskThreshold returns nil only for a finite number in [0, 1].
func ValidateRiskThreshold(ctx context.Context, threshold float64) error {
	frame := binary.LittleEndian.AppendUint64([]byte{floorVersion}, math.Float64bits(threshold))
	out, err := floorCall(ctx, opcodeFloorValidateRisk, frame)
	if err != nil {
		return err
	}
	if len(out) != 2 || out[0] != floorVersion || out[1] != floorValid || !(threshold >= 0 && threshold <= 1) {
		return errFloorAnswer
	}
	return nil
}

// RedactAuthorization returns an Authorization header value with its
// credentials replaced. The name of a known scheme is kept; a value of any
// other shape is replaced whole, and a blank one is "". With an error the
// value is RedactedValue, never the input.
func RedactAuthorization(ctx context.Context, headerValue string) (string, error) {
	if len(headerValue) > maxFloorHeader {
		return RedactedValue, fmt.Errorf("floor: authorization value exceeds %d bytes", maxFloorHeader)
	}
	out, err := floorCall(ctx, opcodeFloorRedactAuth, appendField([]byte{floorVersion}, headerValue))
	if err != nil {
		return RedactedValue, err
	}
	if len(out) == 0 || out[0] != floorVersion {
		return RedactedValue, errFloorAnswer
	}
	text, rest, err := takeField(out[1:])
	if err != nil || len(rest) != 0 || !redacted(headerValue, text) {
		return RedactedValue, errFloorAnswer
	}
	return text, nil
}

// redacted reports whether text can only be a redaction of value: blank for a
// blank value, or RedactedValue with at most a scheme name before it.
func redacted(value, text string) bool {
	if strings.TrimSpace(value) == "" {
		return text == ""
	}
	if text == RedactedValue {
		return true
	}
	scheme, ok := strings.CutSuffix(text, " "+RedactedValue)
	if !ok {
		return false
	}
	switch strings.ToLower(scheme) {
	case "basic", "bearer", "digest", "oauth", "apikey":
		return true
	}
	return false
}

// FloorSelfTestPanic panics on purpose inside the floor's archive, on a
// throwaway handle, and requires what SelfTest requires of the matcher: the
// panic comes back as an error, that handle refuses further work, and the
// shared handle still gives verdicts. nil means the firewall holds. Rust
// prints the induced panic to stderr. Not for a server.
func FloorSelfTestPanic(ctx context.Context) error {
	if ctx == nil {
		return errors.New("gusset: nil context")
	}
	if err := checkPanicFirewall(ctx, opcodeFloorSelfTestPanic); err != nil {
		return err
	}
	probe := FloorRequest{GateProfile: "floor", ActionKind: "press", Effect: "change", TargetRole: "button", RiskThreshold: 1}
	for _, c := range []struct {
		name string
		want FloorDecision
	}{{"Search", FloorDecisionAllow}, {"Delete account", FloorDecisionConfirm}} {
		probe.TargetName = c.name
		v, err := EvaluateFloor(ctx, probe)
		if err != nil {
			return fmt.Errorf("floor verdict after the self-test panic: %w", err)
		}
		if v.Decision != c.want {
			return fmt.Errorf("floor verdict on %q after the self-test panic is %s, want %s", c.name, v.Decision, c.want)
		}
	}
	return nil
}
