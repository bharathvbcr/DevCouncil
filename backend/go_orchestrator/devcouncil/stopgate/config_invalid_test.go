package stopgate_test

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
)

func TestStopGateDeniesAllowWhenGateConfigIsInvalid(t *testing.T) {
	for name, body := range map[string]string{
		"typo key":   "gates:\n  mod: enforce\n",
		"empty mode": "gates:\n  mode:\n",
		"empty map":  "gates:\n  mode: {}\n",
		"nested map": "gates:\n  mode:\n    nested: enforce\n",
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			dir := filepath.Join(root, ".devcouncil")
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "config.yaml"), []byte(body), 0o644); err != nil {
				t.Fatal(err)
			}
			snap := gatescfg.Load(root)
			if snap.VerificationOrigin != gatescfg.OriginInvalid {
				t.Fatalf("expected OriginInvalid for %s, got %+v", name, snap)
			}
			out := stopgate.Run(context.Background(), stopgate.Input{
				Root:            root,
				TaskID:          "TASK-INVALID-CFG",
				GateMode:        snap.VerificationMode,
				GateOrigin:      snap.VerificationOrigin,
				GateConfigPath:  snap.ConfigPath,
				GateConfigError: snap.Error,
			})
			if out.Decision.Allow {
				t.Fatalf("stopgate.Run allowed stop with invalid gate config (%s): %+v", name, out.Decision)
			}
		})
	}
}
