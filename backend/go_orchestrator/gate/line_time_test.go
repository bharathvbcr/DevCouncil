package gate

import (
	"fmt"
	"os"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// ticking is a clock that goes on by step whenever it is read.
func ticking(step time.Duration) func() time.Time {
	at := time.Unix(0, 0)
	return func() time.Time {
		at = at.Add(step)
		return at
	}
}

// shippedLineAllowance is what lineAllowance is outside of tests. TestMain gives
// a line far more, so that a slow machine decides no test that is about
// something else.
var shippedLineAllowance = lineAllowance

func TestMain(m *testing.M) {
	lineAllowance = 10 * time.Minute
	os.Exit(m.Run())
}

func TestTheAllowanceOfALine(t *testing.T) {
	if shippedLineAllowance != policy.LineAllowance {
		t.Errorf("a line gets %s, want %s", shippedLineAllowance, policy.LineAllowance)
	}
}

func manyWrites() string {
	var b strings.Builder
	b.WriteString("touch")
	for i := range 40 {
		fmt.Fprintf(&b, " n%d", i)
	}
	return b.String()
}

func TestTheFilesALineWritesShareItsAllowance(t *testing.T) {
	judged := 0
	judge := func(refuse string) OperationEvaluator {
		return func(target string, _ dc.Operation) (policy.Decision, error) {
			judged++
			if target == refuse {
				return policy.Decision{Action: policy.Deny, Severity: policy.Hard, Rule: policy.RuleSecretPath, Target: target}, nil
			}
			return policy.Decision{Action: policy.Allow, Target: target}, nil
		}
	}
	for _, tt := range []struct {
		step   time.Duration
		refuse string
		want   policy.RuleID
	}{
		{time.Microsecond, "", ""},
		{policy.LineAllowance / 10, "", policy.RuleCommandEngineUnavailable},
		{policy.LineAllowance / 10, "n3", policy.RuleSecretPath},
	} {
		judged = 0
		got, err := EvaluateRedirectsOpsInRootWithOptions(manyWrites(), t.TempDir(), "",
			RedirectOptions{Time: policy.NewLineTime(ticking(tt.step), policy.LineAllowance)}, judge(tt.refuse), nil)
		if err != nil || got.Refused != (tt.want != "") || got.Decision.Rule != tt.want {
			t.Errorf("%+v: %+v, %v", tt, got, err)
		}
		if tt.want != "" && judged > 10 {
			t.Errorf("%+v: went on for %d files", tt, judged)
		}
	}
}

func TestALateLineIsRefusedAndNotVouchedFor(t *testing.T) {
	for _, line := range []string{manyWrites(), "cd src; " + manyWrites(), strings.Repeat("true; ", 400) + "true"} {
		g := newGate(t, nil)
		g.now = ticking(lineAllowance / 10)
		d, err := g.EvaluateCommand(line, nil)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleCommandEngineUnavailable || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%.40s: %+v", line, d)
		}
	}
}
