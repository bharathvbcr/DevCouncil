package gate

import (
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// An invocation of cmd the model does not recognise is refused in every
// posture, yolo included, without the marker a host softens on.
func TestCmdInvocationsOutsideTheModelAreRefusedInEveryPosture(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*", "cmd *", "cmd", "echo *", "printf *", "cp *"}
		for _, command := range []string{
			"cmd /R 'echo x > ../out'",
			"cmd.exe. /C 'echo x > ../out'",
			"cmd x/C 'echo x'",
			"cmd < script.txt",
			"printf 'del x' | cmd",
			"cmd /K 'echo x'",
			"cmd /C 'echo %X%'",
			`cmd /C 'cp "a/b -t ../../outside c" src.txt'`,
		} {
			d, err := g.EvaluateCommand(command, task)
			if err != nil {
				t.Fatal(err)
			}
			if !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
				t.Errorf("posture %s: %q = %+v; want a hard refusal without %s", posture, command, d, policy.DegradedUnreadableOnly)
			}
		}
	}
}

// Unmodelled programs inside cmd /C (Windows file writers and custom tools) are
// refused hard in every posture, even under wildcard allowlists: the policy
// ladder returns Hard RuleCommandOperandUnverifiable, RedirectWritesInRoot
// marks them Opaque=true so EvaluateRedirectsOpsInRoot also fails closed, and
// gate.EvaluateCommand refuses them hard without DegradedUnreadableOnly.
func TestCmdUnmodelledProgramsAreRefusedInEveryPosture(t *testing.T) {
	unmodelled := []string{
		"cmd /C 'xcopy payload git.cmd'",
		"cmd /C 'xcopy payload internal/other.go'",
		"cmd /C 'robocopy src dst git.cmd'",
		"cmd /C 'certutil -decode a.b64 git.cmd'",
		"cmd /C 'makecab a.txt git.cmd'",
		"cmd /C 'mytool src/main.go'",
	}
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*", "cmd *", "xcopy *", "robocopy *", "certutil *", "makecab *", "mytool *"}
		hardRules, _, err := flags.EffectiveHardRules(g.Flags)
		if err != nil {
			t.Fatal(err)
		}
		cg := policy.CommandGate{HardRules: hardRules, Root: g.Root}
		for _, command := range unmodelled {
			pd := cg.EvaluateCommand(command, task)
			if !pd.Blocked() || pd.Severity != policy.Hard || pd.Rule != policy.RuleCommandOperandUnverifiable {
				t.Errorf("posture %s: CommandGate.EvaluateCommand(%q) = %+v; want hard %s",
					posture, command, pd, policy.RuleCommandOperandUnverifiable)
			}
			d, err := g.EvaluateCommand(command, task)
			if err != nil {
				t.Fatal(err)
			}
			if !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) ||
				!strings.Contains(d.Reason, "without cmd /C") {
				t.Errorf("posture %s: %q = %+v; want a hard refusal without %s telling caller to run without cmd /C",
					posture, command, d, policy.DegradedUnreadableOnly)
			}
			set, err := policy.RedirectWritesInRoot(command, g.Root)
			if err != nil || !set.Opaque {
				t.Errorf("posture %s: RedirectWritesInRoot(%q) = %+v, %v; want Opaque=true", posture, command, set, err)
			}
		}
	}
}
