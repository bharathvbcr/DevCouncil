package pipeline

import (
	"bytes"
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// A base that was cut keeps what its preview found and is still not a pass, and
// one that git could not read is a preview that did not run. Only git saying
// the file was not there makes it a new file with nothing to compare; a directory
// was there. Read as a pathspec, `:app.go` is `app.go`, which is not new.
func TestRunPreviewsReportsABaseItCouldNotRead(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	root, _, _ := setupTestGitRepo(t)
	big := append([]byte("package app\n"), bytes.Repeat([]byte("// filler\n"), PreviewMaxFileBytes/10)...)
	if err := os.WriteFile(filepath.Join(root, "big.go"), append(big, "func Gone() {}\n"...), 0o644); err != nil {
		t.Fatal(err)
	}
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-c", "user.name=T", "-c", "user.email=t@example.com"}, args...)...)
		cmd.Dir = root
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	// Two paths that are source files at the head and were none at the base.
	if err := os.MkdirAll(filepath.Join(root, "dir.go"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "dir.go", "in.go"), []byte("package app\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	git("add", ".")
	git("update-index", "--add", "--cacheinfo", "160000,"+strings.Repeat("1", 40)+",sub.go")
	git("commit", "-qm", "big")
	base := git("rev-parse", "HEAD")

	bin := filepath.Join(t.TempDir(), "devmap")
	script := `#!/bin/sh
cat >/dev/null
printf '%s\n' '{"file_path":"app.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[],"broken_callers":{"items":[]}}'
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	session, err := proc.NewGitSession(root)
	if err != nil {
		t.Fatal(err)
	}
	dm := devmap.New(bin, root)
	defer dm.Close()

	run := func(rev string) map[string]string {
		got := map[string]string{}
		for _, r := range RunPreviews(context.Background(), session, dm, rev, []string{"app.go", "big.go", "dir.go", "new.go", "sub.go", ":app.go"}, nil) {
			switch {
			case r.Err != nil && r.Report != nil:
				got[r.Path] = "report and error"
			case r.Err != nil:
				got[r.Path] = "error"
			case r.Skipped:
				got[r.Path] = "skipped"
			default:
				got[r.Path] = "report"
			}
		}
		return got
	}
	trace := filepath.Join(t.TempDir(), "trace")
	t.Setenv("GIT_TRACE", trace)
	if got := run(base); len(got) != 3 || got["app.go"] != "report" || got["big.go"] != "report and error" || got["dir.go"] != "report" {
		t.Errorf("at a readable base: %v", got)
	}
	// A renamed file is new under its name, and a range can hold thousands.
	log, err := os.ReadFile(trace)
	if n := strings.Count(string(log), "new.go"); err != nil || n != 1 {
		t.Errorf("git was started %d times for a new file, want 1 (%v):\n%s", n, err, log)
	}
	t.Setenv("GIT_TRACE", "0")
	if got := run(strings.Repeat("0", 39) + "1"); len(got) != 6 || got["app.go"] != "error" || got["new.go"] != "error" {
		t.Errorf("at a base git does not have: %v", got)
	}
	// Out of time before git could say whether the file is new.
	dm.Timeout = time.Nanosecond
	if got := run(base); len(got) != 6 || got["new.go"] != "skipped" {
		t.Errorf("without time to ask: %v", got)
	}
}
