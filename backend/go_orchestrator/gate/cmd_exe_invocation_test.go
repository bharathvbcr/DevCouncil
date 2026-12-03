package gate

import (
	"slices"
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
