package proc

import (
	"path/filepath"
	"testing"
)

func TestCargoTargetDirFollowsCargoTargetDir(t *testing.T) {
	ws := filepath.Join(t.TempDir(), "rust")
	abs := filepath.Join(t.TempDir(), "target-lane")
	for _, c := range []struct{ name, env, want string }{
		{"unset", "", filepath.Join(ws, "target")},
		{"blank", "  ", filepath.Join(ws, "target")},
		{"absolute", abs, abs},
		{"absolute with spaces around", " " + abs + "\n", abs},
		{"relative, resolved against the workspace as cargo does", "out/t", filepath.Join(ws, "out", "t")},
	} {
		t.Run(c.name, func(t *testing.T) {
			t.Setenv("CARGO_TARGET_DIR", c.env)
			if got := CargoTargetDir(ws); got != c.want {
				t.Errorf("CargoTargetDir(%q) with CARGO_TARGET_DIR=%q = %q, want %q", ws, c.env, got, c.want)
			}
		})
	}
}
