package gate

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// markedBothWays reports whether a refused line carries the softening marker
// from gate.Gate and from a plane composed as Manvi's serve plane is.
func markedBothWays(t *testing.T, line string, allowed []string) (gated, served bool) {
	t.Helper()
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = allowed
	d, err := g.EvaluateCommand(line, task)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() {
		t.Fatalf("gate: %q = %+v; want a refusal", line, d)
	}
	root := t.TempDir()
	scope := &dc.Task{ID: "host", AllowedCommands: allowed}
	s := policy.CommandGate{HardRules: true, Root: root}.EvaluateCommand(line, scope)
	if !s.Blocked() {
		t.Fatalf("serve: %q = %+v; want a refusal", line, s)
	}
	refusal, err := EvaluateRedirectsOpsInRoot(line, root, "host", false, func(target string, _ dc.Operation) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
	}, func(siblingRoot, target string, op dc.Operation) (policy.Decision, error) {
		return EvaluateSiblingHardRules(siblingRoot, target, op, true, nil, nil), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if !refusal.Refused && s.Severity == policy.Hard && policy.IsUnreadableRule(s.Rule) {
		s = policy.WithUnreadableOnly(s)
	}
	return slices.Contains(d.Degraded, policy.DegradedUnreadableOnly), slices.Contains(s.Degraded, policy.DegradedUnreadableOnly)
}

// R5: the backstop reads cmd only in command position. A Go repository's
// cmd/ directory named as an argument keeps the marker, as it did before the
// backstop read the whole line; cmd run by a launcher, or spelled as a
// Windows path, still never gets it.
func TestUnreadableOnlyBackstopReadsCommandPositionOnly(t *testing.T) {
	allowed := []string{"*", "go *", "ls *", "echo *", "gsudo *", "conhost *"}
	for _, line := range []string{
		"cd x && go vet ./cmd",
		"cd x && ls cmd",
		"cd x && go test ./cmd/...",
		"cd x && go build ./cmd/...",
		"cd x && ls src",
		"cd cmd && go build",
		"cd x && echo cmd",
	} {
		if gated, served := markedBothWays(t, line, allowed); !gated || !served {
			t.Errorf("%q: marker gate=%v serve=%v; want it on both", line, gated, served)
		}
	}
	for _, line := range []string{
		"cd x && gsudo cmd /C 'echo hi'",
		`cd x && C:\Windows\System32\CMD.EXE. /C 'echo hi'`,
		"cd x && conhost cmd.exe /C 'echo hi'",
		"cd x && echo $(cmd /C 'echo hi')",
		"cd x; cmd /C 'echo hi'",
	} {
		if gated, served := markedBothWays(t, line, allowed); gated || served {
			t.Errorf("%q: marker gate=%v serve=%v; want it on neither", line, gated, served)
		}
	}
}
