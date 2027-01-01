//go:build unix && cgo

package gussetfn

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"math"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/gusset"
)

func floorAsk(name string) FloorRequest {
	return FloorRequest{
		GateProfile: "floor", ActionKind: "press", Effect: "change", TargetName: name,
		TargetRole: "button", Reason: "change_approval", RiskScore: 0.1, RiskThreshold: 0.8,
	}
}

func wantFailClosed(t *testing.T, what string, v FloorVerdict, err error) {
	t.Helper()
	if err == nil || v.Decision != FloorDecisionConfirm || v.Code != FloorCodeFailClosed {
		t.Errorf("%s: %+v, %v; want a FAIL_CLOSED confirm and an error", what, v, err)
	}
}

// The table Jarvis tests its client against, through the boundary. The file
// is byte-identical to Jarvis's internal/app/testdata/floor-safety-parity.json.
func TestFloorParityFixtureAcrossTheBoundary(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "testdata", "floor-safety-parity.json"))
	if err != nil {
		t.Fatal(err)
	}
	var fix struct {
		VerdictCases []struct {
			Name         string
			Request      FloorRequest
			WantDecision FloorDecision `json:"want_decision"`
			WantCode     string        `json:"want_code"`
			WantCategory string        `json:"want_category"`
			ExpectError  bool          `json:"expect_error"`
		} `json:"verdict_cases"`
		RiskCases []struct {
			Name  string
			Value float64
			Valid bool
		} `json:"risk_threshold_cases"`
		RedactCases []struct{ Name, Input, Want string } `json:"redact_authorization_cases"`
	}
	if err := json.Unmarshal(raw, &fix); err != nil {
		t.Fatal(err)
	}
	if len(fix.VerdictCases) < 15 || len(fix.RiskCases) < 6 || len(fix.RedactCases) < 10 {
		t.Fatalf("only %d/%d/%d cases loaded", len(fix.VerdictCases), len(fix.RiskCases), len(fix.RedactCases))
	}
	ctx := context.Background()
	for _, c := range fix.VerdictCases {
		v, err := EvaluateFloor(ctx, c.Request)
		if c.ExpectError {
			wantFailClosed(t, c.Name, v, err)
			continue
		}
		if err != nil || v.Decision != c.WantDecision || v.Code != c.WantCode || v.Category != c.WantCategory {
			t.Errorf("%s: %+v, %v; want %s %q %q", c.Name, v, err, c.WantDecision, c.WantCode, c.WantCategory)
		}
	}
	for _, c := range fix.RiskCases {
		if err := ValidateRiskThreshold(ctx, c.Value); (err == nil) != c.Valid {
			t.Errorf("%s: %v, want valid=%v", c.Name, err, c.Valid)
		}
	}
	for _, c := range fix.RedactCases {
		if got, err := RedactAuthorization(ctx, c.Input); err != nil || got != c.Want {
			t.Errorf("%s: %q, %v; want %q", c.Name, got, err, c.Want)
		}
	}
}

func TestFloorRefusesABadRequestAndStaysUsable(t *testing.T) {
	ctx := context.Background()
	big := strings.Repeat("a", maxFloorField+1)
	for name, change := range map[string]func(*FloorRequest){
		"NaN score":           func(r *FloorRequest) { r.RiskScore = math.NaN() },
		"NaN threshold":       func(r *FloorRequest) { r.RiskThreshold = math.NaN() },
		"infinite threshold":  func(r *FloorRequest) { r.RiskThreshold = math.Inf(1) },
		"negative score":      func(r *FloorRequest) { r.RiskScore = -0.1 },
		"score past one":      func(r *FloorRequest) { r.RiskScore = 1.1 },
		"no profile":          func(r *FloorRequest) { r.GateProfile = "" },
		"unknown profile":     func(r *FloorRequest) { r.GateProfile = "yolo" },
		"oversized name":      func(r *FloorRequest) { r.TargetName = big },
		"oversized reason":    func(r *FloorRequest) { r.Reason = big },
		"oversized category":  func(r *FloorRequest) { r.FloorCategories = []string{big} },
		"too many categories": func(r *FloorRequest) { r.FloorCategories = make([]string, maxFloorCategories+1) },
		"blank category":      func(r *FloorRequest) { r.FloorCategories = []string{" "} },
		"invalid UTF-8":       func(r *FloorRequest) { r.TargetName = "Search\xff" },
	} {
		r := floorAsk("Search")
		change(&r)
		v, err := EvaluateFloor(ctx, r)
		wantFailClosed(t, name, v, err)
		if poisoned(err) {
			t.Fatalf("%s poisoned the handle: %v", name, err)
		}
	}
	for _, bad := range []float64{math.NaN(), math.Inf(1), math.Inf(-1), -1, 2} {
		if err := ValidateRiskThreshold(ctx, bad); err == nil {
			t.Errorf("ValidateRiskThreshold(%v) = nil", bad)
		}
	}
	if v, err := EvaluateFloor(ctx, floorAsk("Search")); err != nil || v.Decision != FloorDecisionAllow {
		t.Fatalf("after refusals: %+v, %v", v, err)
	}
}

// Go's bounds are the engine's: a request at every limit crosses (in a
// buffer) and is answered well inside floorTimeout.
func TestFloorLargestRequestIsAnswered(t *testing.T) {
	r := floorAsk(strings.Repeat("a ", maxFloorField/2))
	r.Effect = "read" // a change needs a label that says something
	r.TargetRole, r.Reason = r.TargetName, r.TargetName
	for range maxFloorCategories {
		r.FloorCategories = append(r.FloorCategories, strings.Repeat("z", maxFloorCategory))
	}
	v, err := EvaluateFloor(context.Background(), r)
	if err != nil || v.Decision != FloorDecisionAllow {
		t.Fatalf("%+v, %v", v, err)
	}
	if got, err := RedactAuthorization(context.Background(), "Bearer "+strings.Repeat("s", maxFloorHeader-7)); err != nil || got != "Bearer [REDACTED]" {
		t.Fatalf("%q, %v", got, err)
	}
}

func TestFloorContextsFailClosed(t *testing.T) {
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	expired, cancel := context.WithDeadline(context.Background(), time.Now().Add(-time.Second))
	defer cancel()
	for want, ctx := range map[error]context.Context{context.Canceled: cancelled, context.DeadlineExceeded: expired} {
		v, err := EvaluateFloor(ctx, floorAsk("Search"))
		wantFailClosed(t, want.Error(), v, err)
		if !errors.Is(err, want) {
			t.Errorf("err = %v, want %v", err, want)
		}
		if err := ValidateRiskThreshold(ctx, 0.5); !errors.Is(err, want) {
			t.Errorf("ValidateRiskThreshold = %v, want %v", err, want)
		}
		if got, err := RedactAuthorization(ctx, "x SECRET"); !errors.Is(err, want) || got != RedactedValue {
			t.Errorf("RedactAuthorization = %q, %v", got, err)
		}
	}
	//lint:ignore SA1012 a nil context is what is under test
	v, err := EvaluateFloor(nil, floorAsk("Search")) //nolint:staticcheck
	wantFailClosed(t, "nil context", v, err)
	// An opcode already on the context must not reach the frame.
	v, err = EvaluateFloor(gusset.ContextWithOpcode(context.Background(), opcodeFloorSelfTestPanic), floorAsk("Search"))
	if err != nil || v.Decision != FloorDecisionAllow {
		t.Errorf("under another opcode: %+v, %v", v, err)
	}
}

func TestFloorErrorsHoldNoSecret(t *testing.T) {
	ctx := context.Background()
	r := floorAsk("SECRET\xff")
	r.GateProfile = "SECRET"
	v, err := EvaluateFloor(ctx, r)
	if err == nil || strings.Contains(err.Error()+v.Reason, "SECRET") {
		t.Errorf("%+v, %v", v, err)
	}
	for _, in := range []string{"Bearer SECRET\xff", "SECRET" + strings.Repeat("x", maxFloorHeader)} {
		got, err := RedactAuthorization(ctx, in)
		if err == nil || got != RedactedValue || strings.Contains(err.Error(), "SECRET") {
			t.Errorf("%q, %v", got, err)
		}
	}
}

func verdictFrame(decision byte, code, category, reason string) []byte {
	b := []byte{floorVersion, decision}
	return appendField(appendField(appendField(b, code), category), reason)
}

// The decoder must not read an allow out of anything but a whole, consistent
// allow, whatever archive is linked.
func TestDecodeFloorRejectsWhatItDoesNotKnow(t *testing.T) {
	allow := verdictFrame(floorAllow, "", "", "ok")
	if v, err := decodeFloor(allow); err != nil || v.Decision != FloorDecisionAllow {
		t.Fatalf("%+v, %v", v, err)
	}
	for cut := range allow {
		if _, err := decodeFloor(allow[:cut]); err == nil {
			t.Errorf("accepted %d of %d bytes", cut, len(allow))
		}
	}
	for d := range 256 {
		if b := byte(d); b != floorAllow && b != floorConfirm && b != floorUnasked {
			if _, err := decodeFloor(verdictFrame(b, "", "", "")); err == nil {
				t.Errorf("accepted decision byte %d", d)
			}
		}
	}
	version := bytes.Clone(allow)
	version[0] = 2
	huge := binary.LittleEndian.AppendUint32([]byte{floorVersion, floorAllow}, math.MaxUint32)
	for name, b := range map[string][]byte{
		"zeros":                make([]byte, 14),
		"trailing byte":        append(bytes.Clone(allow), 0),
		"other version":        version,
		"length past the end":  huge,
		"allow with a code":    verdictFrame(floorAllow, "FLOOR_PROTECTED", "", ""),
		"allow with category":  verdictFrame(floorAllow, "", "send", ""),
		"confirm without code": verdictFrame(floorConfirm, "", "", ""),
		"protected, no name":   verdictFrame(floorConfirm, "FLOOR_PROTECTED", "", ""),
		"unasked, wrong code":  verdictFrame(floorUnasked, "RISK_THRESHOLD", "", ""),
		"invalid UTF-8":        verdictFrame(floorConfirm, "X", "", "\xff"),
	} {
		if v, err := decodeFloor(b); err == nil {
			t.Errorf("%s: accepted as %+v", name, v)
		}
	}
}

func TestRefuteAllow(t *testing.T) {
	allow := FloorVerdict{Decision: FloorDecisionAllow}
	if err := refuteAllow(floorAsk("Search"), allow); err != nil {
		t.Fatal(err)
	}
	for name, change := range map[string]func(*FloorRequest){
		"unasked":      func(r *FloorRequest) { r.Unasked = true },
		"strict":       func(r *FloorRequest) { r.GateProfile = "strict" },
		"at threshold": func(r *FloorRequest) { r.RiskScore = r.RiskThreshold },
		"NaN score":    func(r *FloorRequest) { r.RiskScore = math.NaN() },
		"NaN limit":    func(r *FloorRequest) { r.RiskThreshold = math.NaN() },
		"limit of 80":  func(r *FloorRequest) { r.RiskThreshold = 80 },
	} {
		r := floorAsk("Search")
		change(&r)
		if refuteAllow(r, allow) == nil {
			t.Errorf("%s: an allow was believed", name)
		}
	}
}

func TestRedactedAcceptsOnlyARedaction(t *testing.T) {
	for _, c := range []struct {
		value, text string
		want        bool
	}{
		{"Bearer s", "Bearer [REDACTED]", true}, {"s", "[REDACTED]", true}, {" ", "", true},
		{"Bearer s", "Bearer s", false}, {"s", "s [REDACTED]", false}, {"s", "", false},
		{" ", "[REDACTED]", false}, {"Bearer s", "Bearer s [REDACTED]", false},
	} {
		if got := redacted(c.value, c.text); got != c.want {
			t.Errorf("redacted(%q, %q) = %v", c.value, c.text, got)
		}
	}
}

// A panic in the floor comes back as an error with a confirm verdict, and the
// next question is answered on a new handle.
func TestFloorPanicFailsClosedAndRecovers(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	if err := FloorSelfTestPanic(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := floorCall(ctx, opcodeFloorSelfTestPanic, nil); !errors.Is(err, gusset.ErrPanic) {
		t.Fatalf("a panic on the shared handle = %v, want ErrPanic", err)
	}
	if v, err := EvaluateFloor(ctx, floorAsk("Delete account")); err != nil || v.Category != "delete" {
		t.Fatalf("after a panic: %+v, %v", v, err)
	}
}

// Panics on the shared handle while others ask: an answer is the right one or
// an error, never an allow of a protected action.
func TestFloorUnderPoisonIsNeverWrong(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	var wg sync.WaitGroup
	for range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for range 50 {
				v, err := EvaluateFloor(ctx, floorAsk("Pay now"))
				if v.Decision != FloorDecisionConfirm || (err == nil && v.Category != "payment") {
					t.Errorf("%+v, %v", v, err)
				}
			}
		}()
	}
	for range 5 {
		_, _ = floorCall(ctx, opcodeFloorSelfTestPanic, nil)
	}
	wg.Wait()
}
