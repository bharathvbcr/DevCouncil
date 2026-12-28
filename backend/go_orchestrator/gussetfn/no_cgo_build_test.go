package gussetfn

import (
	"os"
	"os/exec"
	"slices"
	"strings"
	"testing"
)

// TestAHostWithoutCgoDoesNotNeedGusset holds the host to building with
// CGO_ENABLED=0. gusset refuses to compile on a unix target without cgo, and a
// consumer that builds this way has no gusset checkout for go.mod's replace, so
// one import of it from a file such a build compiles breaks both.
func TestAHostWithoutCgoDoesNotNeedGusset(t *testing.T) {
	const (
		host   = "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/cmd/devcouncil"
		pkg    = "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/gussetfn"
		gusset = "github.com/bharathvbcr/gusset"
	)
	for _, goos := range []string{"linux", "darwin"} {
		for _, cgo := range []string{"0", "1"} {
			t.Run(goos+" cgo="+cgo, func(t *testing.T) {
				cmd := exec.Command("go", "list", "-deps", host)
				cmd.Env = append(os.Environ(), "GOOS="+goos, "GOARCH=arm64", "CGO_ENABLED="+cgo)
				var stderr strings.Builder
				cmd.Stderr = &stderr
				out, err := cmd.Output()
				if err != nil {
					t.Fatalf("go list: %v\n%s", err, stderr.String())
				}
				deps := strings.Fields(string(out))
				if !slices.Contains(deps, pkg) {
					t.Fatalf("the host does not import %s; this test no longer looks at the right package", pkg)
				}
				// With cgo the engine must be there, or a change that drops it from
				// every build would read as this test passing.
				if got, want := slices.Contains(deps, gusset), cgo == "1"; got != want {
					t.Errorf("host imports gusset = %v, want %v", got, want)
				}
			})
		}
	}
}
