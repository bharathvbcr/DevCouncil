package gate

import (
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// N3: cmd behind a wrapper's options or a launcher is refused hard, without
// the softening marker.
func TestCmdBehindWrapperOptionsIsRefusedHard(t *testing.T) {
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"*", "echo *", "xargs *", "env *", "timeout *", "nice *", "find *", "conhost *"}
	for _, command := range []string{
		"echo x | xargs -0 cmd /C",
		"env -i cmd /C 'echo x > ../o'",
		"timeout 5 cmd /C 'echo hi'",
		"nice -n 5 cmd /C 'echo hi'",
		"find . -execdir cmd /C x ';'",
		"conhost cmd /C 'echo hi'",
	} {
		d, err := g.EvaluateCommand(command, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%q = %+v; want a hard refusal without %s", command, d, policy.DegradedUnreadableOnly)
		}
	}
}

// N2: a plane that judges writes without the root (Manvi's serve plane calls
// EvaluateRedirects so) composes the ladder's verdict the way serve.policy
// does: an unreadable hard refusal whose writes pass gets the marker. A
// planted program must not be such a refusal.
func TestPlantedProgramOnARootlessRedirectPlaneIsNotSoftened(t *testing.T) {
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "git.cmd"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	command := "cmd /C 'git status'"
	scope := &dc.Task{ID: "host", AllowedCommands: []string{"git *"}}
	d := policy.CommandGate{HardRules: true, Root: root}.EvaluateCommand(command, scope)
	unreadable := d.Blocked() && d.Severity == policy.Hard && policy.IsUnreadableRule(d.Rule)
	if !d.Blocked() || d.Severity != policy.Hard {
		t.Fatalf("ladder = %+v; want a hard refusal", d)
	}
	refusal, err := EvaluateRedirectsOpsInRoot(command, root, "host", false, func(target string, _ dc.Operation) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
	}, func(siblingRoot, target string, op dc.Operation) (policy.Decision, error) {
		return EvaluateSiblingHardRules(siblingRoot, target, op, true, nil, nil), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if !refusal.Refused && unreadable {
		d = policy.WithUnreadableOnly(d)
	}
	if slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
		t.Errorf("planted program on a root-less redirect plane = %+v; it carries %s", d, policy.DegradedUnreadableOnly)
	}
}
