package main

import (
	"encoding/json/jsontext"
	"encoding/json/v2"
	"flag"
	"fmt"
	"io"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog"
)

const logsHelp = `devcouncil logs — where the mcp and hook modes write their durable log

Usage:
  devcouncil logs [--path] [--tail N] [--hook] [--json]

  --path     print only the log directory
  --tail N   print the last N lines of the mcp log (newest archive + live file)
  --hook     with --tail, read the hook log (devcouncil-hook) instead
  --json     one JSON object on stdout

Directory: DEVCOUNCIL_LOG_DIR (absolute), else ~/Library/Logs/DevCouncil on
macOS, %LOCALAPPDATA%\DevCouncil\logs on Windows, else
$XDG_STATE_HOME/devcouncil/logs or ~/.local/state/devcouncil/logs.
DEVCOUNCIL_FILE_LOG=0 turns the log off; DEVCOUNCIL_LOG_LEVEL=debug adds detail.
`

type logsRetention struct {
	Days         int   `json:"days"`
	MaxDirBytes  int64 `json:"max_dir_bytes"`
	MaxFileBytes int64 `json:"max_file_bytes"`
}

type logsTail struct {
	Stem  string   `json:"stem"`
	Lines []string `json:"lines"`
}

// logsReport is the `devcouncil logs --json` object.
type logsReport struct {
	Dir       string                `json:"dir"`
	Enabled   bool                  `json:"enabled"`
	Retention logsRetention         `json:"retention"`
	Files     []durablelog.FileInfo `json:"files"`
	Tail      *logsTail             `json:"tail,omitempty"`
}

func runLogs(args []string) int {
	fs := flag.NewFlagSet("logs", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	pathOnly := fs.Bool("path", false, "")
	asJSON := fs.Bool("json", false, "")
	hook := fs.Bool("hook", false, "")
	tail := fs.Int("tail", 0, "")
	for _, a := range args {
		if a == "-h" || a == "--help" || a == "help" {
			console.Error(logsHelp)
			return 0
		}
	}
	if err := fs.Parse(args); err != nil || fs.NArg() > 0 || *tail < 0 {
		console.Errorf("devcouncil logs: bad arguments %v\n", args)
		console.Error(logsHelp)
		return 2
	}
	opts := durableLogOptions("mcp")
	dir, err := durablelog.ResolveDir(opts)
	if err != nil {
		console.Errorf("devcouncil logs: %v\n", err)
		return 1
	}
	if *pathOnly {
		if *asJSON {
			return emitLogsJSON(struct {
				Dir string `json:"dir"`
			}{dir})
		}
		console.Println(dir)
		return 0
	}
	all, err := durablelog.List(dir)
	if err != nil {
		console.Errorf("devcouncil logs: %v\n", err)
		return 1
	}
	rep := logsReport{Dir: dir, Enabled: !durablelog.Disabled(opts), Files: []durablelog.FileInfo{},
		Retention: logsRetention{Days: durablelog.DefaultRetentionDays, MaxDirBytes: durablelog.DefaultMaxDirBytes, MaxFileBytes: durablelog.DefaultMaxFileBytes}}
	for _, f := range all {
		if f.Stem == logMCPStem || f.Stem == logHookStem {
			rep.Files = append(rep.Files, f)
		}
	}
	if *tail > 0 {
		stem := logMCPStem
		if *hook {
			stem = logHookStem
		}
		lines, err := durablelog.Tail(dir, stem, *tail)
		if err != nil {
			console.Errorf("devcouncil logs: %v\n", err)
			return 1
		}
		if lines == nil {
			lines = []string{}
		}
		rep.Tail = &logsTail{Stem: stem, Lines: lines}
	}
	if *asJSON {
		return emitLogsJSON(rep)
	}
	console.Printf("dir: %s\n", dir)
	if !rep.Enabled {
		console.Printf("file logging is off (%s)\n", logDisableEnv)
	}
	console.Printf("retention: %d days, %d MiB per directory, rotate at %d MiB or at the UTC day change\n",
		rep.Retention.Days, rep.Retention.MaxDirBytes>>20, rep.Retention.MaxFileBytes>>20)
	if len(rep.Files) == 0 {
		console.Println("files: none")
	}
	for _, f := range rep.Files {
		console.Printf("%10d  %s  %s\n", f.Bytes, f.Modified.Format(time.RFC3339), f.Name)
	}
	if rep.Tail != nil {
		for _, l := range rep.Tail.Lines {
			console.Println(l)
		}
	}
	return 0
}

func emitLogsJSON(v any) int {
	b, err := json.Marshal(v, jsontext.WithIndent("  "))
	if err != nil {
		console.Errorf("devcouncil logs: %v\n", err)
		return 1
	}
	if err := console.RawJSON(append(b, '\n')); err != nil {
		console.Errorf("devcouncil logs: %v\n", fmt.Errorf("write: %w", err))
		return 1
	}
	return 0
}
