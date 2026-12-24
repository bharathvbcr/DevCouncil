package devcouncil_test

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// fakeWaylode writes a waylode-mcp that runs body into dir, and makes dir the
// only place one can be found.
func fakeWaylode(t *testing.T, dir, body string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("the fake waylode-mcp is a shell script")
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "waylode-mcp"), []byte("#!/bin/sh\n"+body+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir)
	t.Setenv("HOME", t.TempDir())
}

func authTask(t *testing.T, mode string) *devcouncil.LeaseService {
	t.Helper()
	return leaseServiceWithTask(t, mode, []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
}

func checkout(svc *devcouncil.LeaseService, force bool) map[string]any {
	return svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", force)
}

func TestWaylodeCheckerRefusesARepositoryLocalBinary(t *testing.T) {
	svc := authTask(t, "enforce")
	ran := filepath.Join(t.TempDir(), "ran")
	fakeWaylode(t, filepath.Join(svc.Root, "bin"), "echo ran > '"+ran+"'; echo '{}'")

	report, err := devcouncil.WaylodeMCPCollisionChecker(context.Background(), svc.Root, []string{"src/auth.rs"})
	if !errors.Is(err, proc.ErrRepositoryLocal) {
		t.Fatalf("want ErrRepositoryLocal, got report %+v, err %v", report, err)
	}

	blocked := checkout(svc, false)
	if blocked["ok"] != false || blocked["code"] != "remote_collision_check_failed" {
		t.Fatalf("a refused binary must not read as an absent one, got %v", blocked)
	}
	if _, err := os.Stat(ran); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("the repository-local waylode-mcp was executed (stat: %v)", err)
	}
}

func TestWaylodeCheckerAbsentLeavesCheckoutUnaffected(t *testing.T) {
	svc := authTask(t, "enforce")
	t.Setenv("PATH", t.TempDir())
	t.Setenv("HOME", t.TempDir())

	report, err := devcouncil.WaylodeMCPCollisionChecker(context.Background(), svc.Root, []string{"src/auth.rs"})
	if report != nil || err != nil {
		t.Fatalf("absent waylode-mcp: want (nil, nil), got (%+v, %v)", report, err)
	}
	got := checkout(svc, false)
	if got["ok"] != true {
		t.Fatalf("absent waylode-mcp must not block, got %v", got)
	}
	for _, key := range []string{"remote_collision_error", "remote_blast_error"} {
		if v, has := got[key]; has {
			t.Fatalf("absent waylode-mcp must not report %s, got %v", key, v)
		}
	}
}

func TestWaylodeCheckerRejectsOutputThatIsNotAnObject(t *testing.T) {
	for _, output := range []string{"null", "[]", `"clean"`, ""} {
		t.Run(output, func(t *testing.T) {
			svc := authTask(t, "advisory")
			fakeWaylode(t, t.TempDir(), "printf '%s\\n' '"+output+"'")

			report, err := devcouncil.WaylodeMCPCollisionChecker(context.Background(), svc.Root, []string{"src/auth.rs"})
			if err == nil {
				t.Fatalf("output %q was accepted as %+v", output, report)
			}
			got := checkout(svc, false)
			if got["ok"] != true {
				t.Fatalf("advisory mode must not block on a failed check, got %v", got)
			}
			if msg, _ := got["remote_collision_error"].(string); msg == "" {
				t.Fatalf("the failed check reads as clean: %v", got)
			}
		})
	}
}

func TestWaylodeCheckerSurfacesAPartialReport(t *testing.T) {
	for name, tc := range map[string]struct{ body, want string }{
		"unexplained": {`echo '{"remote_collisions":[]}'; exit 3`, "partial"},
		"explained":   {`echo '{"remote_blast_error":"graph walk timed out"}'; exit 3`, "graph walk timed out"},
		"exit zero":   {`echo '{"remote_blast_error":"graph walk timed out"}'`, "graph walk timed out"},
	} {
		t.Run(name, func(t *testing.T) {
			svc := authTask(t, "enforce")
			fakeWaylode(t, t.TempDir(), tc.body)
			got := checkout(svc, false)
			if got["ok"] != true {
				t.Fatalf("a partial report is a notice, not a block, got %v", got)
			}
			if msg, _ := got["remote_blast_error"].(string); !strings.Contains(msg, tc.want) {
				t.Fatalf("remote_blast_error = %q, want it to contain %q", msg, tc.want)
			}
		})
	}
}

func TestWaylodeCheckerCompleteReportCarriesNoError(t *testing.T) {
	svc := authTask(t, "enforce")
	fakeWaylode(t, t.TempDir(), "echo '{}'")
	got := checkout(svc, false)
	if got["ok"] != true {
		t.Fatalf("clean report must not block, got %v", got)
	}
	for _, key := range []string{"remote_collision_error", "remote_blast_error"} {
		if v, has := got[key]; has {
			t.Fatalf("clean report must not carry %s, got %v", key, v)
		}
	}
}

func TestBlockedCheckoutKeepsThePartialReportNotice(t *testing.T) {
	svc := authTask(t, "enforce")
	fakeWaylode(t, t.TempDir(),
		`echo '{"remote_collisions":[{"path":"src/auth.rs","collision_kind":"shared_symbol"}]}'; exit 3`)
	got := checkout(svc, false)
	if got["code"] != "remote_symbol_collision" {
		t.Fatalf("a partial report's collision must still block, got %v", got)
	}
	if msg, _ := got["remote_blast_error"].(string); msg == "" {
		t.Fatalf("blocked payload dropped remote_blast_error: %v", got)
	}
}

func TestForcedCheckoutKeepsTheFailedCheckVisible(t *testing.T) {
	svc := authTask(t, "enforce")
	svc.CollisionChecker = func(context.Context, string, []string) (*devcouncil.RemoteCollisionReport, error) {
		return nil, errors.New("waylode daemon unreachable")
	}
	got := checkout(svc, true)
	if got["ok"] != true || got["remote_collision_error"] != "waylode daemon unreachable" {
		t.Fatalf("forced checkout must succeed and name the failed check, got %v", got)
	}
}
