package main

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/mcp"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// TestDispatchMCPHelpDoesNotBlockOnStdin verifies that `devcouncil mcp --help`
// and `-h` print usage and exit 0 immediately instead of hanging waiting for
// JSON-RPC frames on stdin.
func TestDispatchMCPHelpDoesNotBlockOnStdin(t *testing.T) {
	// Replace os.Stdin with an open pipe that never writes or closes, so a
	// regression that enters Serve() would hang instead of returning immediately.
	pr, pw, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	oldStdin := os.Stdin
	os.Stdin = pr
	t.Cleanup(func() {
		os.Stdin = oldStdin
		_ = pw.Close()
		_ = pr.Close()
	})

	for _, argv := range [][]string{
		{"mcp", "--help"},
		{"mcp", "-h"},
		{"mcp", "help"},
		{"mcp-server", "--help"},
	} {
		t.Run(strings.Join(argv, "_"), func(t *testing.T) {
			done := make(chan struct {
				code   int
				stderr string
			}, 1)
			go func() {
				stderr, restore := swapStderr(t)
				code := dispatch(argv)
				restore()
				done <- struct {
					code   int
					stderr string
				}{code, stderr.String()}
			}()
			select {
			case res := <-done:
				if res.code != 0 {
					t.Fatalf("%v exited %d, want 0; stderr=%q", argv, res.code, res.stderr)
				}
				if !strings.Contains(res.stderr, "devcouncil mcp") || !strings.Contains(res.stderr, "repo_path") {
					t.Fatalf("%v stderr missing mcp usage: %q", argv, res.stderr)
				}
			case <-time.After(2 * time.Second):
				t.Fatalf("%v hung waiting on stdin", argv)
			}
		})
	}
}

func TestDispatchMCPRejectsUnknownArguments(t *testing.T) {
	for _, argv := range [][]string{
		{"mcp", "bogus"},
		{"mcp", "--bogus"},
		{"mcp", "serve", "serve"},
		{"mcp", "--project-root", "relative/path"},
		{"mcp-server", "not-a-subcmd"},
	} {
		t.Run(strings.Join(argv, "_"), func(t *testing.T) {
			stderr, restore := swapStderr(t)
			code := dispatch(argv)
			restore()
			if code != 2 {
				t.Fatalf("%v exited %d, want 2; stderr=%q", argv, code, stderr.String())
			}
		})
	}
}

// TestMCPServerRoutesMultipleReposViaRepoPathAndRoot proves a single global MCP
// server can serve two distinct repositories using per-call repo_path / root.
func TestMCPServerRoutesMultipleReposViaRepoPathAndRoot(t *testing.T) {
	bin := testsupport.DCStore(t)
	t.Setenv("PATH", filepath.Dir(bin)+string(os.PathListSeparator)+os.Getenv("PATH"))

	makeRepo := func(taskID string) string {
		root := t.TempDir()
		if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
			t.Fatal(err)
		}
		testsupport.SeedTask(t, gatescfg.DefaultWorkbenchDB(root), testsupport.TaskSeed{
			ID: taskID, Title: "seed " + taskID, Status: "ready",
		})
		return root
	}
	repo1 := makeRepo("TASK-ONE")
	repo2 := makeRepo("TASK-TWO")

	pool := newMCPRegistryPool(io.Discard, "devcouncil mcp")
	defer pool.Close()

	st1 := openStore(repo1)
	if st1 != nil {
		defer st1.Close()
	}
	reg := newMCPRegistry(repo1, st1, io.Discard)
	reg.ResolveRepo = pool.Get

	pr, pw := io.Pipe()
	out := &lockedBuffer{}
	srv := &mcp.Server{Registry: reg, ResolveRegistry: pool.Get, In: pr, Out: out, Err: io.Discard}
	done := make(chan error, 1)
	go func() { done <- srv.Serve() }()
	defer func() {
		_ = pw.Close()
		<-done
	}()

	call := func(id int, args map[string]any) map[string]any {
		t.Helper()
		frame, _ := json.Marshal(map[string]any{
			"jsonrpc": "2.0",
			"id":      id,
			"method":  "tools/call",
			"params": map[string]any{
				"name":      "devcouncil_next_task",
				"arguments": args,
			},
		})
		if _, err := pw.Write(append(frame, '\n')); err != nil {
			t.Fatal(err)
		}
		deadline := time.Now().Add(15 * time.Second)
		for time.Now().Before(deadline) {
			for _, line := range out.lines() {
				var env struct {
					ID     int `json:"id"`
					Result struct {
						Content []struct {
							Text string `json:"text"`
						} `json:"content"`
					} `json:"result"`
				}
				if json.Unmarshal([]byte(line), &env) == nil && env.ID == id && len(env.Result.Content) > 0 {
					var payload map[string]any
					if err := json.Unmarshal([]byte(env.Result.Content[0].Text), &payload); err != nil {
						t.Fatalf("bad tool payload %q: %v", env.Result.Content[0].Text, err)
					}
					return payload
				}
			}
			time.Sleep(10 * time.Millisecond)
		}
		t.Fatalf("no reply for id=%d", id)
		return nil
	}

	if got := call(1, map[string]any{}); got["task_id"] != "TASK-ONE" {
		t.Fatalf("default root got %+v, want TASK-ONE", got)
	}
	if got := call(2, map[string]any{"repo_path": repo2}); got["task_id"] != "TASK-TWO" {
		t.Fatalf("repo_path=repo2 got %+v, want TASK-TWO", got)
	}
	if got := call(3, map[string]any{"root": repo1}); got["task_id"] != "TASK-ONE" {
		t.Fatalf("root=repo1 got %+v, want TASK-ONE", got)
	}
	if got := call(4, map[string]any{"root": repo2}); got["task_id"] != "TASK-TWO" {
		t.Fatalf("root=repo2 got %+v, want TASK-TWO", got)
	}
	_ = devcouncil.ServedToolNames()
}

const helperMCPProcessEnv = "DEVCOUNCIL_TEST_MCP_PROCESS"

// TestHelperDevCouncilMCPProcess runs `devcouncil mcp` in a child test process
// when helperMCPProcessEnv is set, exiting directly so the testing harness
// does not write "PASS" onto the JSON-RPC stdout stream.
func TestHelperDevCouncilMCPProcess(t *testing.T) {
	if os.Getenv(helperMCPProcessEnv) != "1" {
		t.Skip("runs only as the devcouncil mcp child process")
	}
	os.Exit(dispatch([]string{"mcp"}))
}

// TestMCPServeWithoutProjectRootEnvUsesWorktreeCwdAndRepoPath verifies that
// launching `devcouncil mcp` (with no DEVCOUNCIL_PROJECT_ROOT and no
// --project-root) from a git worktree's working directory serves that worktree
// by default while still routing per-call repo_path/root arguments to sibling
// worktrees.
func TestMCPServeWithoutProjectRootEnvUsesWorktreeCwdAndRepoPath(t *testing.T) {
	bin := testsupport.DCStore(t)
	t.Setenv("PATH", filepath.Dir(bin)+string(os.PathListSeparator)+os.Getenv("PATH"))
	git := testsupport.Tool(t, "git")

	runCmdIn := func(dir, command string, args ...string) {
		t.Helper()
		cmd := exec.Command(command, args...)
		cmd.Dir = dir
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("%s %v: %v\n%s", command, args, err, out)
		}
	}

	wt1 := t.TempDir()
	for _, args := range [][]string{
		{"init", "-q"},
		{"config", "user.email", "t@example.com"},
		{"config", "user.name", "t"},
	} {
		runCmdIn(wt1, git, args...)
	}
	if err := os.WriteFile(filepath.Join(wt1, "README.md"), []byte("root\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runCmdIn(wt1, git, "add", "README.md")
	runCmdIn(wt1, git, "commit", "-q", "-m", "init")

	wt2 := filepath.Join(t.TempDir(), "wt2")
	runCmdIn(wt1, git, "worktree", "add", "-q", "-b", "wt2", wt2)

	seedWorktree := func(root, taskID string) {
		t.Helper()
		if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
			t.Fatal(err)
		}
		testsupport.SeedTask(t, gatescfg.DefaultWorkbenchDB(root), testsupport.TaskSeed{
			ID: taskID, Title: "seed " + taskID, Status: "ready",
		})
	}
	seedWorktree(wt1, "WT1-TASK")
	seedWorktree(wt2, "WT2-TASK")

	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}

	spawnMCP := func(cwd string) (call func(id int, args map[string]any) map[string]any, closeFn func()) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
		cmd := exec.CommandContext(ctx, self, "-test.run=^TestHelperDevCouncilMCPProcess$")
		cmd.Dir = cwd
		var env []string
		for _, kv := range os.Environ() {
			if strings.HasPrefix(kv, "DEVCOUNCIL_PROJECT_ROOT=") {
				continue
			}
			env = append(env, kv)
		}
		cmd.Env = append(env, helperMCPProcessEnv+"=1", "DEVCOUNCIL_FILE_LOG=0")
		stdin, err := cmd.StdinPipe()
		if err != nil {
			t.Fatal(err)
		}
		stdout, err := cmd.StdoutPipe()
		if err != nil {
			t.Fatal(err)
		}
		var stderr lockedBuffer
		cmd.Stderr = &stderr
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		out := &lockedBuffer{}
		scanDone := make(chan struct{})
		go func() {
			defer close(scanDone)
			sc := bufio.NewScanner(stdout)
			sc.Buffer(nil, 4<<20)
			for sc.Scan() {
				_, _ = out.Write(append(sc.Bytes(), '\n'))
			}
		}()

		send := func(frame map[string]any) {
			t.Helper()
			b, err := json.Marshal(frame)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := stdin.Write(append(b, '\n')); err != nil {
				t.Fatalf("write stdin: %v (stderr=%s)", err, strings.Join(stderr.lines(), "\n"))
			}
		}
		waitReply := func(id int) map[string]any {
			t.Helper()
			deadline := time.Now().Add(15 * time.Second)
			for time.Now().Before(deadline) {
				for _, line := range out.lines() {
					var env struct {
						ID     int `json:"id"`
						Result struct {
							Content []struct {
								Text string `json:"text"`
							} `json:"content"`
						} `json:"result"`
					}
					if json.Unmarshal([]byte(line), &env) == nil && env.ID == id {
						if len(env.Result.Content) > 0 {
							var payload map[string]any
							if err := json.Unmarshal([]byte(env.Result.Content[0].Text), &payload); err != nil {
								t.Fatalf("bad tool payload %q: %v", env.Result.Content[0].Text, err)
							}
							return payload
						}
						return nil
					}
				}
				time.Sleep(10 * time.Millisecond)
			}
			t.Fatalf("no reply for id=%d (stdout=%q stderr=%q)", id, strings.Join(out.lines(), "\n"), strings.Join(stderr.lines(), "\n"))
			return nil
		}

		send(map[string]any{
			"jsonrpc": "2.0",
			"id":      1,
			"method":  "initialize",
			"params": map[string]any{
				"protocolVersion": mcpProbeProtocol,
				"capabilities":    map[string]any{},
				"clientInfo":      map[string]any{"name": "test", "version": "test"},
			},
		})
		_ = waitReply(1)
		send(map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"})

		call = func(id int, args map[string]any) map[string]any {
			t.Helper()
			send(map[string]any{
				"jsonrpc": "2.0",
				"id":      id,
				"method":  "tools/call",
				"params": map[string]any{
					"name":      "devcouncil_next_task",
					"arguments": args,
				},
			})
			return waitReply(id)
		}
		closeFn = func() {
			_ = stdin.Close()
			<-scanDone
			if err := cmd.Wait(); err != nil {
				t.Fatalf("mcp process in %s exited %v (stderr=%s)", cwd, err, strings.Join(stderr.lines(), "\n"))
			}
			cancel()
		}
		return call, closeFn
	}

	callWT1, closeWT1 := spawnMCP(wt1)
	if got := callWT1(10, map[string]any{}); got["task_id"] != "WT1-TASK" {
		closeWT1()
		t.Fatalf("cwd=wt1 default root got %+v, want WT1-TASK", got)
	}
	if got := callWT1(11, map[string]any{"repo_path": wt2}); got["task_id"] != "WT2-TASK" {
		closeWT1()
		t.Fatalf("cwd=wt1 repo_path=wt2 got %+v, want WT2-TASK", got)
	}
	if got := callWT1(12, map[string]any{"root": wt1}); got["task_id"] != "WT1-TASK" {
		closeWT1()
		t.Fatalf("cwd=wt1 root=wt1 got %+v, want WT1-TASK", got)
	}
	closeWT1()

	callWT2, closeWT2 := spawnMCP(wt2)
	if got := callWT2(20, map[string]any{}); got["task_id"] != "WT2-TASK" {
		closeWT2()
		t.Fatalf("cwd=wt2 default root got %+v, want WT2-TASK", got)
	}
	if got := callWT2(21, map[string]any{"repo_path": wt1}); got["task_id"] != "WT1-TASK" {
		closeWT2()
		t.Fatalf("cwd=wt2 repo_path=wt1 got %+v, want WT1-TASK", got)
	}
	closeWT2()
}
