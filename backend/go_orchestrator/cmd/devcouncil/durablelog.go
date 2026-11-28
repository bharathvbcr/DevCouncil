package main

import (
	"context"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog"
)

// The durable log is for the two background modes only: `mcp` and `hook` run
// under hosts that discard stderr. Every other command keeps writing to its
// terminal.
const (
	logAppDir        = "DevCouncil"
	logMCPStem       = "devcouncil"
	logHookStem      = "devcouncil-hook"
	logDirEnv        = "DEVCOUNCIL_LOG_DIR"
	logDisableEnv    = "DEVCOUNCIL_FILE_LOG"
	logLevelEnv      = "DEVCOUNCIL_LOG_LEVEL"
	logFlushTimeout  = 2 * time.Second
	logDefaultTailer = 50
)

var logOwnedStems = []string{logMCPStem, logHookStem}

// durableLogOptions is the DevCouncil configuration of the shared package:
// mcp is eager and the only mode that prunes; hook is lazy and never prunes.
func durableLogOptions(mode string) durablelog.Options {
	o := durablelog.Options{
		AppDir:     logAppDir,
		Stem:       logMCPStem,
		OwnedStems: logOwnedStems,
		DirEnv:     logDirEnv, DisableEnv: logDisableEnv, LevelEnv: logLevelEnv,
		Product: "devcouncil", Mode: mode, Version: version.Version,
		// The first write failure goes to the real stderr, not the log.
		OnError: func(err error) { fmt.Fprintf(os.Stderr, "devcouncil %s: durable log: %v\n", mode, err) },
	}
	switch mode {
	case "mcp":
		o.Prune = true
	case "hook":
		o.Stem = logHookStem
		o.Lazy = true
	}
	return o
}

// openDurableLog never returns nil. A configuration error is said once on the
// real stderr and the returned logger is disabled.
func openDurableLog(mode string) *durablelog.Logger {
	lg, err := durablelog.Open(durableLogOptions(mode))
	if err != nil {
		fmt.Fprintf(os.Stderr, "devcouncil %s: %v\n", mode, err)
	}
	return lg
}

func closeDurableLog(lg *durablelog.Logger, code int) {
	if code != 0 {
		lg.SetOutcome(fmt.Sprintf("exit %d", code))
	}
	ctx, cancel := context.WithTimeout(context.Background(), logFlushTimeout)
	defer cancel()
	lg.Close(ctx)
}

func debugLogRequested() bool {
	return strings.EqualFold(strings.TrimSpace(os.Getenv(logLevelEnv)), "debug")
}
