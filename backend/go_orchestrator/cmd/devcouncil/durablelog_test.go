package main

import (
	"encoding/json/v2"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog"
)

func logRoot(t *testing.T) (dir, root string) {
	t.Helper()
	dir = filepath.Join(t.TempDir(), "logs")
	t.Setenv("DEVCOUNCIL_LOG_DIR", dir)
	t.Setenv("DEVCOUNCIL_FILE_LOG", "")
	t.Setenv("DEVCOUNCIL_LOG_LEVEL", "")
	return dir, t.TempDir()
}

func withEOFStdin(t *testing.T) {
	t.Helper()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	_ = w.Close()
	old := os.Stdin
	os.Stdin = r
	t.Cleanup(func() { os.Stdin = old; _ = r.Close() })
}

func TestMCPWritesMarkersAndMirrorsStderrToTheDurableLog(t *testing.T) {
	dir, root := logRoot(t)
	t.Setenv("DEVCOUNCIL_PROJECT_ROOT", root)
	withEOFStdin(t)
	_, restoreErr := swapStderr(t)
	code := runCLI([]string{"mcp"})
	restoreErr()
	if code != 0 {
		t.Fatalf("exit %d", code)
	}
	b, err := os.ReadFile(filepath.Join(dir, "devcouncil.log"))
	if err != nil {
		t.Fatal(err)
	}
	got := string(b)
	for _, want := range []string{"--- devcouncil mcp start pid ", "(v" + Version + ",", " INFO [mcp] serving root=", "--- devcouncil mcp end pid ", "(outcome ok)"} {
		if !strings.Contains(got, want) {
			t.Errorf("log lacks %q:\n%s", want, got)
		}
	}
}

func TestMCPUsageErrorIsLoggedAndExitsTwo(t *testing.T) {
	dir, _ := logRoot(t)
	_, restoreErr := swapStderr(t)
	code := runCLI([]string{"mcp", "--bogus"})
	restoreErr()
	if code != 2 {
		t.Fatalf("exit %d", code)
	}
	b, _ := os.ReadFile(filepath.Join(dir, "devcouncil.log"))
	if !strings.Contains(string(b), "WARN [stderr] devcouncil mcp: unknown argument: --bogus") || !strings.Contains(string(b), "(outcome exit 2)") {
		t.Errorf("log:\n%s", b)
	}
}

func TestInertHookEventsLeaveNoLogAndFailuresGoToTheHookLogOnly(t *testing.T) {
	dir, root := logRoot(t)
	if code := dispatch([]string{"hook", "user-prompt-submit", "--project-root", root}); code != 0 {
		t.Fatalf("exit %d", code)
	}
	if _, err := os.Stat(dir); err == nil {
		t.Fatal("an inert hook event created the log directory")
	}
	old := time.Now().Add(-20 * 24 * time.Hour)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	stale := filepath.Join(dir, "devcouncil.2026-01-01T000000Z.log")
	if err := os.WriteFile(stale, []byte("old\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	_ = os.Chtimes(stale, old, old)
	if code := dispatch([]string{"hook", "enable"}); code != 1 {
		t.Fatalf("hook enable exit %d", code)
	}
	b, err := os.ReadFile(filepath.Join(dir, "devcouncil-hook.log"))
	if err != nil || !strings.Contains(string(b), "WARN [hook] hook invocation args=enable exit=1") {
		t.Fatalf("hook log = %q, %v", b, err)
	}
	if _, err := os.Stat(filepath.Join(dir, "devcouncil.log")); err == nil {
		t.Error("hook wrote the mcp log")
	}
	time.Sleep(150 * time.Millisecond)
	if _, err := os.Stat(stale); err != nil {
		t.Error("hook mode pruned the directory")
	}
}

func TestHookDebugLevelRecordsInertEvents(t *testing.T) {
	dir, root := logRoot(t)
	t.Setenv("DEVCOUNCIL_LOG_LEVEL", "debug")
	if code := dispatch([]string{"hook", "stop-failure", "--project-root", root}); code != 0 {
		t.Fatalf("exit %d", code)
	}
	b, _ := os.ReadFile(filepath.Join(dir, "devcouncil-hook.log"))
	if !strings.Contains(string(b), "DEBUG [hook] hook invocation") {
		t.Errorf("hook log = %q", b)
	}
}

func TestOptionsPruneOnlyInMCPMode(t *testing.T) {
	if !durableLogOptions("mcp").Prune || durableLogOptions("hook").Prune {
		t.Error("only the mcp mode may prune")
	}
	if !durableLogOptions("hook").Lazy || durableLogOptions("mcp").Lazy {
		t.Error("only the hook mode is lazy")
	}
}

// The test binary must never write to the real per-user log directory: with no
// DEVCOUNCIL_LOG_DIR the shared package is disabled under `go test`.
func TestTestsNeverWriteTheRealUserLogDirectory(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("XDG_STATE_HOME", filepath.Join(home, "state"))
	t.Setenv("LOCALAPPDATA", filepath.Join(home, "local"))
	t.Setenv("DEVCOUNCIL_LOG_DIR", "")
	t.Setenv("DEVCOUNCIL_FILE_LOG", "")
	t.Setenv("DEVCOUNCIL_PROJECT_ROOT", t.TempDir())
	withEOFStdin(t)
	_, restoreErr := swapStderr(t)
	_ = runCLI([]string{"mcp"})
	restoreErr()
	_ = dispatch([]string{"hook", "enable"})
	lg := openDurableLog("mcp")
	if lg.Enabled() {
		t.Error("the durable log is enabled under go test with no explicit directory")
	}
	entries, _ := os.ReadDir(home)
	if len(entries) != 0 {
		t.Errorf("HOME was written to: %v", entries)
	}
}

func TestLogsJSONShape(t *testing.T) {
	dir, _ := logRoot(t)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	for name, body := range map[string]string{"devcouncil.log": "l1\nl2\nl3\n", "devmap.log": "other\n", "devcouncil-hook.log": "h1\n"} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := runCLI([]string{"logs", "--json", "--tail", "2"})
	restoreErr()
	restoreOut()
	if code != 0 {
		t.Fatalf("exit %d", code)
	}
	var rep struct {
		Dir       string `json:"dir"`
		Enabled   bool   `json:"enabled"`
		Retention struct {
			Days         int   `json:"days"`
			MaxDirBytes  int64 `json:"max_dir_bytes"`
			MaxFileBytes int64 `json:"max_file_bytes"`
		} `json:"retention"`
		Files []durablelog.FileInfo `json:"files"`
		Tail  struct {
			Stem  string   `json:"stem"`
			Lines []string `json:"lines"`
		} `json:"tail"`
	}
	if err := json.Unmarshal(stdout.Bytes(), &rep, json.RejectUnknownMembers(true)); err != nil {
		t.Fatalf("%v: %q", err, stdout.String())
	}
	if rep.Dir != dir || !rep.Enabled || rep.Retention.Days != 7 || rep.Retention.MaxDirBytes != 64<<20 || rep.Retention.MaxFileBytes != 2<<20 {
		t.Errorf("report = %+v", rep)
	}
	if len(rep.Files) != 2 {
		t.Errorf("files = %+v (devmap.log is not ours)", rep.Files)
	}
	if rep.Tail.Stem != "devcouncil" || strings.Join(rep.Tail.Lines, ",") != "l2,l3" {
		t.Errorf("tail = %+v", rep.Tail)
	}
}

func TestLogsPathAndEmptyDirectory(t *testing.T) {
	dir, _ := logRoot(t)
	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := runCLI([]string{"logs", "--path"})
	restoreErr()
	restoreOut()
	if code != 0 || strings.TrimSpace(stdout.String()) != dir {
		t.Errorf("--path = %q exit %d", stdout.String(), code)
	}
	stdout, restoreOut = swapStdout(t)
	_, restoreErr = swapStderr(t)
	code = runCLI([]string{"logs", "--json"})
	restoreErr()
	restoreOut()
	if code != 0 || !strings.Contains(stdout.String(), `"files": []`) {
		t.Errorf("empty dir json = %q exit %d", stdout.String(), code)
	}
}

func TestMirrorStderrKeepsTheCallersResult(t *testing.T) {
	var sink strings.Builder
	_, restoreErr := swapStderr(t)
	restore := console.MirrorStderr(&sink)
	n, err := console.Errorf("hello %d\n", 7)
	restore()
	restoreErr()
	if err != nil || n != len("hello 7\n") || sink.String() != "hello 7\n" {
		t.Errorf("n=%d err=%v mirror=%q", n, err, sink.String())
	}
	console.Errorln("after restore") // must not reach the old mirror
	if strings.Contains(sink.String(), "after") {
		t.Error("mirror outlived restore")
	}
}
