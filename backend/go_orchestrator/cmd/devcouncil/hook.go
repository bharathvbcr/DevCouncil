package main

import (
	"context"
	"fmt"
	"log/slog"
	"os"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
)

// runHook is the compatibility boundary for retired lifecycle commands. Event
// calls must never read stdin, open project state, spawn workers or emit host
// decisions. Even malformed legacy flags and future events are inert. Human
// management subcommands have explicit validation and failure receipts.
func runHook(args []string) int {
	code := runHookEvent(args)
	logHook(args, code)
	return code
}

// logHook records a hook invocation in the durable log only when there is
// something to say: a non-zero exit, or DEVCOUNCIL_LOG_LEVEL=debug. A retired
// event that exits 0 stays inert — no goroutine, no file, nothing on any stream
// — and the hook never prunes the log directory.
func logHook(args []string, code int) {
	if code == 0 && !debugLogRequested() {
		return
	}
	lg := openDurableLog("hook")
	lg.Slog().LogAttrs(context.Background(), hookLevel(code), "hook invocation", slog.String("args", strings.Join(args, " ")), slog.Int("exit", code))
	closeDurableLog(lg, code)
}

func hookLevel(code int) slog.Level {
	if code != 0 {
		return slog.LevelWarn
	}
	return slog.LevelDebug
}

func runHookEvent(args []string) int {
	if len(args) == 0 {
		return 0
	}
	switch args[0] {
	case "status":
		return runIntegrateUninstall(append([]string{"--check"}, args[1:]...))
	case "disable":
		return runIntegrateUninstall(args[1:])
	case "enable":
		fmt.Fprintln(os.Stderr, "DevCouncil lifecycle hooks are retired; use DevMap's own integration for index maintenance and DevCouncil MCP tools for verification.")
		return 1
	case "--help", "-h", "help":
		return printHookHelp()
	}
	return 0
}

// printHookHelp writes the help text through the console's stdout and reports
// a failed write. `hook --help` takes the protocol bypass, where no session
// is there to turn a lost write into a failing exit, so the caller must.
func printHookHelp() int {
	if _, err := console.Print(hookHelp); err != nil {
		console.Errorf("hook help: %v\n", err)
		return 1
	}
	return 0
}

const hookHelp = `DevCouncil lifecycle hooks are retired.
Legacy event invocations exit 0 silently without reading stdin or project state.

  dev hook status [--project-root DIR] [--client HOST] [--json]
  dev hook disable [--project-root DIR] [--client HOST] [--dry-run] [--json]
  dev disable hooks [--project-root DIR] [--client HOST] [--dry-run]

Status is read-only: exit 0 means clean, exit 1 means registrations remain or
inspection failed (see the receipt). Cleanup preserves other tools' hooks,
creates backups, and only scans the selected root. Client defaults to all:
claude, cursor, codex, gemini, grok, opencode.
Use --project-root with your home directory to inspect user settings explicitly.
Reload the host session after cleanup. MCP policy and host permissions are unchanged.
`
