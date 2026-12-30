package gate

import (
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// The gate is asked about every command an agent runs, and the command is a
// string a model composed. Deciding must therefore cost a bounded amount, and
// the bound must not depend on the model's restraint.
//
// This is the check that was missing. The ladder is a stack of scans over the
// line and several of them recurse, so cost is a function of length — and
// nothing checked length. Measured before the bound existed, a 1.8 MB line of
// chained substitutions took seven seconds to reach a refusal, and the
// redirect rung re-judged one repeated filename twenty thousand times to
// produce the same verdict twenty thousand times.

// boundsTask allows every command word so the cost being measured is the
// ladder's own, not an allowlist miss short-circuiting it.
func boundsTask() *dc.Task {
	return &dc.Task{
		ID:              "TASK-BOUNDS",
		PlannedFiles:    []dc.PlannedFile{{Path: "src/calc.go", AllowedChange: dc.ChangeModify}},
		AllowedCommands: []string{"*"},
	}
}

// adversarialShapes are the inputs whose cost grows fastest with length: each
// one multiplies a per-clause or per-span cost by a count the input controls.
var adversarialShapes = []struct {
	name string
	make func(n int) string
}{
	{"nested-substitutions", func(n int) string {
		return strings.Repeat("$(", n) + "echo hi" + strings.Repeat(")", n)
	}},
	{"repeated-substitutions", func(n int) string {
		return "echo " + strings.Repeat("$(echo a > b.txt) ", n)
	}},
	{"long-chain-one-target", func(n int) string {
		return strings.TrimSuffix(strings.Repeat("echo a > b.txt && ", n), "&& ")
	}},
	{"long-chain-distinct-targets", func(n int) string {
		var b strings.Builder
		for i := 0; i < n; i++ {
			if i > 0 {
				b.WriteString(" && ")
			}
			b.WriteString("echo a > out")
			b.WriteString(strings.Repeat("x", i%16))
			b.WriteString(".txt")
		}
		return b.String()
	}},
	{"nested-parens", func(n int) string {
		return "echo " + strings.Repeat("(", n) + strings.Repeat(")", n)
	}},
	{"repeated-backticks", func(n int) string {
		return "echo " + strings.Repeat("`echo a`", n)
	}},
	{"long-single-word", func(n int) string {
		return "echo " + strings.Repeat("a", n) + " > b.txt"
	}},
}

// TestEveryCommandDecidesInBoundedTime is the cost invariant.
//
// The budget is deliberately loose — this is a backstop against unbounded work,
// not a benchmark, and a loose budget is one that does not go red on a busy
// machine. What it catches is the shape that grows without limit, which is the
// only thing worth failing over.
//
// A decision over the budget is timed again, and the fastest of the attempts
// counts. The clock also runs while a busy machine runs something else, and that
// can hold up one attempt; work that is really there is slow every time.
//
// A machine can also be slow for every attempt: a loaded CI runner took 2.02 s
// over a word that takes 0.07 s elsewhere. So a decision over the budget is
// then held against the shorter input of its shape, timed on the same machine.
func TestEveryCommandDecidesInBoundedTime(t *testing.T) {
	const attempts = 3
	for _, shape := range adversarialShapes {
		var shorter decisionCost
		for _, n := range []int{1000, 20000, 100000} {
			command := shape.make(n)
			var d policy.Decision
			var elapsed time.Duration
			for attempt := range attempts {
				g := newGate(t, nil)
				start := time.Now()
				decision, err := g.EvaluateCommand(command, boundsTask())
				took := time.Since(start)
				if err != nil {
					t.Fatalf("%s n=%d: %v", shape.name, n, err)
				}
				if attempt == 0 || took < elapsed {
					d, elapsed = decision, took
				}
				if elapsed <= decisionBudget {
					break
				}
				t.Logf("%s n=%d: attempt %d took %v", shape.name, n, attempt+1, took.Round(time.Millisecond))
			}
			cost := decisionCost{bytes: len(command), took: elapsed}
			if why := cost.unbounded(shorter); why != "" {
				t.Errorf("%s n=%d (%d bytes) took at least %v to decide in each of %d attempts, over the %v budget; %s",
					shape.name, n, len(command), elapsed.Round(time.Millisecond), attempts, decisionBudget, why)
			}
			shorter = cost
			t.Logf("%-28s n=%-7d %8d bytes  %-22s %v",
				shape.name, n, len(command), verdictOf(d), elapsed.Round(time.Millisecond))
		}
	}
}

const (
	// decisionBudget is what a decision may take with no questions asked.
	decisionBudget = 2 * time.Second
	// decisionCeiling is what no machine's slowness excuses.
	decisionCeiling = 5 * decisionBudget
	// costGrowth is how much more a byte may cost in the longer input. The
	// lengths tested are at least five times apart, so work that grows with
	// the square of the length passes it.
	costGrowth = 3
)

// decisionCost is the time one decision took over a command of some length.
type decisionCost struct {
	bytes int
	took  time.Duration
}

// unbounded says why c is not the cost of bounded work, or nothing when it is.
// shorter is the same shape at a smaller length, or zero when there is none, and
// then the budget alone decides.
func (c decisionCost) unbounded(shorter decisionCost) string {
	switch {
	case c.took <= decisionBudget:
		return ""
	case c.took > decisionCeiling:
		return "no machine is that slow"
	case shorter.bytes == 0:
		return "there is no shorter input to hold it against"
	}
	perByte := float64(c.took) / float64(c.bytes)
	if perByte > costGrowth*float64(shorter.took)/float64(shorter.bytes) {
		return "cost is growing with an input the caller controls"
	}
	return ""
}

// TestASlowMachineIsNotUnboundedWork holds the judgement above to both sides:
// the times a loaded runner gave pass, and growth, a first input over the budget
// and anything past the ceiling do not.
func TestASlowMachineIsNotUnboundedWork(t *testing.T) {
	ms := time.Millisecond
	for _, c := range []struct {
		name          string
		cost, shorter decisionCost
		bounded       bool
	}{
		{"within the budget", decisionCost{100013, 1900 * ms}, decisionCost{20013, 14 * ms}, true},
		{"a loaded runner", decisionCost{100013, 2024 * ms}, decisionCost{20013, 433 * ms}, true},
		{"cost squared", decisionCost{100013, 2500 * ms}, decisionCost{20013, 100 * ms}, false},
		{"no shorter input", decisionCost{18005, 2100 * ms}, decisionCost{}, false},
		{"past the ceiling", decisionCost{100013, 10001 * ms}, decisionCost{20013, 2000 * ms}, false},
	} {
		if why := c.cost.unbounded(c.shorter); (why == "") != c.bounded {
			t.Errorf("%s: unbounded = %q, want bounded = %v", c.name, why, c.bounded)
		}
	}
}

// TestOversizedCommandsAreRefusedWithoutBeingRead pins the bound itself.
func TestOversizedCommandsAreRefusedWithoutBeingRead(t *testing.T) {
	// One byte over is refused; the same shape under the limit is not refused
	// *for length*. Both halves matter: a bound that refuses everything would
	// pass the first check alone.
	under := "echo " + strings.Repeat("a", 1000) + " > src/calc.go"
	g := newGate(t, nil)
	d, err := g.EvaluateCommand(under, boundsTask())
	if err != nil {
		t.Fatal(err)
	}
	if d.Rule == policy.RuleCommandTooLong {
		t.Fatalf("a %d-byte command was refused for length; the bound is too tight", len(under))
	}

	over := "echo " + strings.Repeat("a", 200<<10) + " > src/calc.go"
	g = newGate(t, nil)
	d, err = g.EvaluateCommand(over, boundsTask())
	if err != nil {
		t.Fatal(err)
	}
	if d.Rule != policy.RuleCommandTooLong {
		t.Fatalf("a %d-byte command got rule %q, want %q", len(over), d.Rule, policy.RuleCommandTooLong)
	}
	if d.Severity != policy.Hard {
		t.Errorf("severity %q, want hard: a length bound no posture can relax is the point of it", d.Severity)
	}
	// Target travels into logs, transcripts and the TUI. Echoing back the
	// megabytes that triggered the rule would move the cost rather than bound
	// it.
	if len(d.Target) > 128 {
		t.Errorf("the refusal carried %d bytes of the offending command back in Target", len(d.Target))
	}
	if strings.Contains(d.Target, strings.Repeat("a", 64)) {
		t.Error("the refusal quoted the command it refused for being too long")
	}
}

func verdictOf(d policy.Decision) string {
	if d.Blocked() {
		return "deny:" + string(d.Rule)
	}
	return string(d.Action)
}
