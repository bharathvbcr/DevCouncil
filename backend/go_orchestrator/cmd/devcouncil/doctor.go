package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

const doctorHelp = `devcouncil doctor — which store next_task reads, and what it holds

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, and how many
ready items it holds: all of them, and how many next_task would offer under the
gate mode in force (a task with a blocking gap is not offered under enforce).
Exits 1 when the store cannot be read.

--mcp also starts each MCP server an agent here is given (this host's
"devcouncil mcp" and "devmap mcp"), runs initialize and tools/list under a
bound, and reports how long each took and whether this host's server
advertises exactly the tools this binary serves. A server that could not be
started is reported not_run, never ok, and either one exits 1. When MCP calls
fail, "devcouncil tool call" answers the devcouncil_* tools from the shell.
`

// doctorReport is what `devcouncil doctor` says.
type doctorReport struct {
	OK          bool   `json:"ok"`
	Root        string `json:"root"`
	WorkbenchDB string `json:"workbench_db"`
	DBOrigin    string `json:"workbench_db_origin"`
	ConfigPath  string `json:"config_path"`
	GateMode    string `json:"gate_mode"`
	// ReadyItems is every ready, unheld item of this repository. Offered is how
	// many of them next_task hands out under GateMode; Blocked is the ones with
	// a blocking gap, which only advisory and off offer, and last.
	ReadyItems int      `json:"ready_items"`
	Offered    int      `json:"offered_by_next_task"`
	Blocked    int      `json:"blocked_by_gaps"`
	NextTask   string   `json:"next_task,omitempty"`
	Problems   []string `json:"problems,omitempty"`
	Warnings   []string `json:"warnings,omitempty"`
	// MCP is present only under --mcp.
	MCP []mcpProbe `json:"mcp,omitempty"`
}

func runDoctor(args []string) int {
	jsonOut := false
	probeMCP := false
	root := ""
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			console.Error(doctorHelp)
			return 0
		case "--json":
			jsonOut = true
		case "--mcp":
			probeMCP = true
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			root = r
		default:
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	root, err := resolveRoot(root)
	if err != nil {
		console.Errorf("doctor: %v\n", err)
		return 2
	}
	report := inspectStore(root)
	if probeMCP {
		report.MCP = probeMCPServers(console.Context(), root)
		for _, p := range report.MCP {
			if p.Status != "ok" {
				report.Problems = append(report.Problems, fmt.Sprintf("mcp %s: %s: %s", p.Server, p.Status, p.Reason))
				report.OK = false
			}
		}
	}
	if jsonOut {
		if err := console.JSON(report); err != nil {
			return 1
		}
	} else {
		printDoctor(report)
	}
	if !report.OK {
		return 1
	}
	return 0
}

// inspectStore asks the store the questions next_task depends on. Every
// question that cannot be answered is a problem, never a zero.
func inspectStore(root string) doctorReport {
	snap := gatescfg.Resolve(root)
	report := doctorReport{
		Root: root, WorkbenchDB: gatescfg.DefaultWorkbenchDB(root), DBOrigin: gatescfg.OriginDefault,
		ConfigPath: snap.ConfigPath, GateMode: snap.VerificationMode,
	}
	if w := devmapSessionTelemetryWarning(root); w != "" {
		report.Warnings = append(report.Warnings, w)
	}
	if snap.Error != "" {
		report.Problems = append(report.Problems, "gate config: "+snap.Error)
	}
	loc, err := gatescfg.ResolveWorkbenchDB(root)
	report.WorkbenchDB, report.DBOrigin = loc.Path, loc.Origin
	if err != nil {
		report.Problems = append(report.Problems, "workbench.db: "+err.Error())
		return report
	}
	if _, err := os.Stat(loc.Path); err != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("no task store at %s (create a task with `devcouncil task create`)", loc.Path))
		return report
	}
	client := dcstoreClient(root, loc.Path)
	if client == nil {
		report.Problems = append(report.Problems, "no dcstore can run against the task store (`devcouncil install dcstore`)")
		return report
	}
	defer client.Close()
	ctx := console.Context()
	if err := client.Available(ctx); err != nil {
		report.Problems = append(report.Problems, err.Error())
		return report
	}
	// All of it, then what the gate mode lets next_task offer: two asks, so the
	// difference is visible rather than assumed.
	all, err := client.ReadyTasks(ctx, store.ReadyAdvisory)
	if err != nil {
		report.Problems = append(report.Problems, "ready: "+err.Error())
		return report
	}
	offered, err := client.ReadyTasks(ctx, store.ReadyMode(report.GateMode))
	if err != nil {
		report.Problems = append(report.Problems, "ready: "+err.Error())
		return report
	}
	report.ReadyItems, report.Offered = len(all), len(offered)
	for _, t := range all {
		if !t.ReadyToCheckout {
			report.Blocked++
		}
	}
	if len(offered) > 0 {
		report.NextTask = offered[0].ID
	}
	report.OK = len(report.Problems) == 0
	return report
}

func printDoctor(r doctorReport) {
	console.Printf("task store:   %s (%s)\n", r.WorkbenchDB, r.DBOrigin)
	console.Printf("gate mode:    %s\n", r.GateMode)
	if r.ReadyItems > 0 || r.OK {
		console.Printf("ready items:  %d (%d offered by next_task under %s, %d blocked by gaps)\n",
			r.ReadyItems, r.Offered, r.GateMode, r.Blocked)
		if r.NextTask != "" {
			console.Printf("next task:    %s\n", r.NextTask)
		}
	}
	for _, p := range r.MCP {
		if p.Status == "ok" {
			console.Printf("mcp %-10s ok: started %d ms, initialize %d ms, tools/list %d ms, %d tools\n",
				p.Server, p.StartMS, p.InitializeMS, p.ToolsListMS, p.Tools)
		} else {
			console.Printf("mcp %-10s %s: %s\n", p.Server, p.Status, p.Reason)
			if p.Stderr != "" {
				console.Printf("               stderr: %s\n", p.Stderr)
			}
		}
	}
	for _, w := range r.Warnings {
		console.Printf("warning:      %s\n", w)
	}
	for _, p := range r.Problems {
		console.Printf("problem:      %s\n", p)
	}
}

const (
	doctorSessionDirScanCap = 4096
	doctorSessionReportCap  = 20
	doctorSessionMaxBytes   = 8 * 1024 * 1024
)

type devmapSessionReportSummary struct {
	QueryCount                   *int64 `json:"query_count"`
	SessionQueryCount            *int64 `json:"session_query_count"`
	SessionQueriedBeforeRotation bool   `json:"session_queried_before_rotation"`
	UnreadableLines              int64  `json:"unreadable_lines"`
}

// devmapSessionTelemetryWarning performs a strictly read-only, bounded,
// symlink-safe scan of recent DevMap session reports (`sessions/*.json`) and
// returns a non-fatal warning when recent sessions recorded zero DevMap
// queries. Never creates directories or files.
func devmapSessionTelemetryWarning(root string) string {
	stateDir := repomap.StateDir(root)
	// Refuse symlinked state/codeintel/sessions directories.
	for _, dir := range []string{
		stateDir,
		filepath.Join(stateDir, "codeintel"),
		filepath.Join(stateDir, "codeintel", "sessions"),
	} {
		info, err := os.Lstat(dir)
		if err != nil || info.Mode()&os.ModeSymlink != 0 || !info.IsDir() {
			return ""
		}
	}
	sessionsDir := filepath.Join(stateDir, "codeintel", "sessions")
	f, err := os.Open(sessionsDir)
	if err != nil {
		return ""
	}
	defer f.Close()

	entries, err := f.ReadDir(doctorSessionDirScanCap)
	if err != nil && err != io.EOF {
		return ""
	}

	type candidate struct {
		name    string
		modTime time.Time
	}
	var candidates []candidate
	for _, entry := range entries {
		name := entry.Name()
		if !strings.HasSuffix(name, ".json") || name == "gaps.json" {
			continue
		}
		if entry.Type()&os.ModeSymlink != 0 || !entry.Type().IsRegular() {
			continue
		}
		info, err := entry.Info()
		if err != nil || info.Mode()&os.ModeSymlink != 0 || !info.Mode().IsRegular() {
			continue
		}
		candidates = append(candidates, candidate{name: name, modTime: info.ModTime()})
	}
	if len(candidates) == 0 {
		return ""
	}
	sort.Slice(candidates, func(i, j int) bool {
		return candidates[i].modTime.After(candidates[j].modTime)
	})
	if len(candidates) > doctorSessionReportCap {
		candidates = candidates[:doctorSessionReportCap]
	}

	inspected := 0
	zeroQuery := 0
	for _, c := range candidates {
		path := filepath.Join(sessionsDir, c.name)
		info, err := os.Lstat(path)
		if err != nil || info.Mode()&os.ModeSymlink != 0 || !info.Mode().IsRegular() || info.Size() > doctorSessionMaxBytes {
			continue
		}
		raw, err := os.ReadFile(path)
		if err != nil {
			continue
		}
		var summary devmapSessionReportSummary
		if err := json.Unmarshal(raw, &summary); err != nil {
			continue
		}
		inspected++
		if sessionReportIsZeroQuery(summary) {
			zeroQuery++
		}
	}
	if zeroQuery == 0 {
		return ""
	}
	return fmt.Sprintf(
		"%d of the %d most recent DevMap session report(s) recorded zero DevMap queries; run `devmap doctor` to check hooks and attribution",
		zeroQuery, inspected,
	)
}

func sessionReportIsZeroQuery(s devmapSessionReportSummary) bool {
	if s.SessionQueriedBeforeRotation || s.UnreadableLines > 0 {
		return false
	}
	if s.SessionQueryCount != nil {
		return *s.SessionQueryCount == 0
	}
	return s.QueryCount != nil && *s.QueryCount == 0
}
