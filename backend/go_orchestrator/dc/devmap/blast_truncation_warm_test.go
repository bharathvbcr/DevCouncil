//go:build !windows

package devmap

import (
	"context"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

// The MCP server caps a result at 64 KiB and takes no --max-json-bytes. An
// answer it cut is asked for again from the CLI; one it did not is kept.
func TestAWarmBlastThatCameBackCutIsReaskedOfTheCLI(t *testing.T) {
	for _, tc := range []struct {
		mode    string
		wantCLI bool
	}{{"warm-ok", false}, {"cut-blast", true}} {
		t.Run(tc.mode, func(t *testing.T) {
			root := t.TempDir()
			logFile := filepath.Join(t.TempDir(), "calls.log")
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			c := New(makeWarmPRGateHelperBin(t, tc.mode, root, logFile), root)
			c.EnableWarmMCPContext(ctx)
			defer c.Close()
			b, err := c.Blast(ctx, "HEAD~1")
			if err != nil {
				t.Fatal(err)
			}
			if b.Truncation != nil {
				t.Errorf("the cut warm answer was returned: %+v", b.Truncation)
			}
			log, err := os.ReadFile(logFile)
			if err != nil {
				t.Fatal(err)
			}
			if !strings.Contains(string(log), "mcp_call:devmap_blast") {
				t.Errorf("blast did not go over warm MCP:\n%s", log)
			}
			wantArgv := "cli:--json blast --since HEAD~1 --max-json-bytes=" + strconv.Itoa(blastJSONBudget)
			if got := strings.Contains(string(log), wantArgv); got != tc.wantCLI {
				t.Errorf("CLI re-asked = %t, want %t:\n%s", got, tc.wantCLI, log)
			}
		})
	}
}
