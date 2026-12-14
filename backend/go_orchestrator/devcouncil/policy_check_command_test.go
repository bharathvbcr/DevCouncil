package devcouncil_test

import (
	"context"
	"errors"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func enforcingCommandGate(t *testing.T, root string) *gate.Gate {
	t.Helper()
	reg, err := flags.NewHarnessRegistry("")
	if err != nil {
		t.Fatal(err)
	}
	for key, value := range map[string]string{
		flags.PolicyFileMode:    flags.ModeEnforce,
		flags.PolicyCommandMode: flags.ModeEnforce,
		flags.PolicyHardRules:   "true",
	} {
		if err := reg.Set(flags.Human, key, value); err != nil {
			t.Fatal(err)
		}
	}
	g, err := gate.New(reg, root, nil)
	if err != nil {
		t.Fatal(err)
	}
	return g
}

func policyCheckCommand(t *testing.T, reg *devcouncil.Registry, args map[string]any) any {
	t.Helper()
	out, err := reg.Call(context.Background(), "devcouncil_policy_check_command", args)
	if err != nil {
		t.Fatalf("%v: %v", args, err)
	}
	return out
}

func TestPolicyCheckCommandDeniesUnsafeWindowsCmdExe(t *testing.T) {
	root := t.TempDir()
	reg := devcouncil.NewRegistry(root, scopedStore(t), enforcingCommandGate(t, root))

	deniedCommands := []string{
		`cmd /C "echo x > .env"`,
		`cmd /C "type .env"`,
		`cmd /C "rd /s /q ."`,
	}

	for _, cmd := range deniedCommands {
		// Unleased (task_id omitted) must still enforce hard safety, secret-path, and Windows cmd /C rules.
		for _, args := range []map[string]any{
			{"command": cmd},
			{"command": cmd, "task_id": "TASK-1"},
		} {
			out := policyCheckCommand(t, reg, args)
			m, ok := out.(map[string]any)
			if !ok || m["ok"] != true {
				t.Fatalf("%v: got %T %+v, want ok=true verdict", args, out, out)
			}
			if m["command"] != cmd {
				t.Errorf("%v: command = %v, want %q", args, m["command"], cmd)
			}
			allowed, ok := m["allowed"].(bool)
			if !ok {
				t.Fatalf("%v: allowed is %T, want bool", args, m["allowed"])
			}
			if allowed {
				t.Errorf("%v: expected command to be denied, got allowed=true (decision=%+v)", args, m["decision"])
			}
			d, ok := m["decision"].(policy.Decision)
			if !ok || !d.Blocked() {
				t.Errorf("%v: decision = %T %+v, want blocked policy.Decision", args, m["decision"], m["decision"])
			}
		}
	}
}

func TestPolicyCheckCommandAllowsSafeCommand(t *testing.T) {
	root := t.TempDir()
	reg := devcouncil.NewRegistry(root, scopedStore(t), enforcingCommandGate(t, root))

	out := policyCheckCommand(t, reg, map[string]any{"command": "echo hello"})
	m, ok := out.(map[string]any)
	if !ok || m["ok"] != true {
		t.Fatalf("got %T %+v, want ok=true verdict", out, out)
	}
	if m["command"] != "echo hello" {
		t.Errorf("command = %v, want %q", m["command"], "echo hello")
	}
	if m["allowed"] != true {
		t.Errorf("allowed = %v, want true (decision=%+v)", m["allowed"], m["decision"])
	}
}

func TestPolicyCheckCommandWithoutGateReturnsNotInitialized(t *testing.T) {
	t.Run("nil gate", func(t *testing.T) {
		reg := devcouncil.NewRegistry(t.TempDir(), nil, nil)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok"})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok {
			t.Fatalf("got %T %+v, want ErrorPayload", out, out)
		}
		if payload.OK || payload.Code != "not_initialized" {
			t.Errorf("payload = %+v, want ok=false code=not_initialized", payload)
		}
	})

	t.Run("OpenGate error", func(t *testing.T) {
		reg := devcouncil.NewRegistry(t.TempDir(), nil, nil)
		reg.OpenGate = func() (*gate.Gate, error) {
			return nil, errors.New("corrupt config.yaml")
		}
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok"})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok {
			t.Fatalf("got %T %+v, want ErrorPayload", out, out)
		}
		if payload.OK || payload.Code != "not_initialized" {
			t.Errorf("payload = %+v, want ok=false code=not_initialized", payload)
		}
		if !strings.Contains(payload.Error, "corrupt config.yaml") {
			t.Errorf("error = %q, want cause mentioned", payload.Error)
		}
	})
}

func TestPolicyCheckCommandArgumentAndTaskErrors(t *testing.T) {
	root := t.TempDir()
	g := enforcingCommandGate(t, root)

	t.Run("empty command", func(t *testing.T) {
		reg := devcouncil.NewRegistry(root, nil, g)
		for _, args := range []map[string]any{
			{},
			{"command": ""},
			{"command": "   "},
		} {
			out := policyCheckCommand(t, reg, args)
			payload, ok := out.(devcouncil.ErrorPayload)
			if !ok || payload.OK || payload.Code != "missing_argument" {
				t.Errorf("%v: got %T %+v, want ok=false code=missing_argument", args, out, out)
			}
		}
	})

	t.Run("empty task_id fails with invalid_argument", func(t *testing.T) {
		reg := devcouncil.NewRegistry(root, nil, g)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok", "task_id": ""})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok || payload.OK || payload.Code != "invalid_argument" {
			t.Fatalf("got %T %+v, want ok=false code=invalid_argument", out, out)
		}
		if !strings.Contains(payload.Error, "task_id") {
			t.Errorf("error = %q, want task_id mentioned", payload.Error)
		}
	})

	t.Run("undeclared argument refused", func(t *testing.T) {
		reg := devcouncil.NewRegistry(root, nil, g)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok", "shell": "bash"})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok || payload.OK || payload.Code != "invalid_argument" {
			t.Fatalf("got %T %+v, want ok=false code=invalid_argument", out, out)
		}
	})

	t.Run("no store for task_id", func(t *testing.T) {
		reg := devcouncil.NewRegistry(root, nil, g)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok", "task_id": "TASK-1"})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok || payload.OK || payload.Code != "not_initialized" {
			t.Fatalf("got %T %+v, want ok=false code=not_initialized", out, out)
		}
	})

	t.Run("store unreadable", func(t *testing.T) {
		broken := store.New(filepath.Join(t.TempDir(), "no-such-dcstore"), filepath.Join(t.TempDir(), "state.sqlite"))
		reg := devcouncil.NewRegistry(root, broken, g)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok", "task_id": "TASK-1"})
		payload, ok := out.(devcouncil.ErrorPayload)
		if !ok || payload.OK || payload.Code != "store_error" {
			t.Fatalf("got %T %+v, want ok=false code=store_error", out, out)
		}
	})

	t.Run("unknown task_id", func(t *testing.T) {
		reg := devcouncil.NewRegistry(root, scopedStore(t), g)
		out := policyCheckCommand(t, reg, map[string]any{"command": "echo ok", "task_id": "TASK-404"})
		m, ok := out.(map[string]any)
		if !ok || m["ok"] != false || m["code"] != "not_found" || m["task_id"] != "TASK-404" {
			t.Fatalf("got %T %+v, want ok=false code=not_found task_id=TASK-404", out, out)
		}
	})
}
