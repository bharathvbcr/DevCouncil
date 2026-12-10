package main

import (
	"bytes"
	"context"
	json "encoding/json/v2"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const devmapDoctorBudget = 15 * time.Second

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
	ReadyItems               int      `json:"ready_items"`
	Offered                  int      `json:"offered_by_next_task"`
	Blocked                  int      `json:"blocked_by_gaps"`
	NextTask                 string   `json:"next_task,omitempty"`
	DevmapDB                 string   `json:"devmap_db,omitempty"`
	DevmapSearchIndexDamaged bool     `json:"devmap_search_index_damaged,omitempty"`
	Problems                 []string `json:"problems,omitempty"`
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

// inspectStore asks the store the questions next_task depends on, and inspects
// the workspace devmap store when present. Every question that cannot be
// answered is a problem, never a zero.
func inspectStore(root string) doctorReport {
	snap := gatescfg.Resolve(root)
	report := doctorReport{
		Root: root, WorkbenchDB: gatescfg.DefaultWorkbenchDB(root), DBOrigin: gatescfg.OriginDefault,
		ConfigPath: snap.ConfigPath, GateMode: snap.VerificationMode,
	}
	ctx := console.Context()
	inspectWorkbenchStore(ctx, root, snap, &report)
	inspectDevmapStore(ctx, root, &report)
	report.OK = len(report.Problems) == 0
	return report
}

func inspectWorkbenchStore(ctx context.Context, root string, snap gatescfg.Snapshot, report *doctorReport) {
	if snap.Error != "" {
		report.Problems = append(report.Problems, "gate config: "+snap.Error)
	}
	loc, err := gatescfg.ResolveWorkbenchDB(root)
	report.WorkbenchDB, report.DBOrigin = loc.Path, loc.Origin
	if err != nil {
		report.Problems = append(report.Problems, "workbench.db: "+err.Error())
		return
	}
	if _, err := os.Stat(loc.Path); err != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("no task store at %s (create a task with `devcouncil task create`)", loc.Path))
		return
	}
	client := dcstoreClient(root, loc.Path)
	if client == nil {
		report.Problems = append(report.Problems, "no dcstore can run against the task store (`devcouncil install dcstore`)")
		return
	}
	defer client.Close()
	if err := client.Available(ctx); err != nil {
		report.Problems = append(report.Problems, err.Error())
		return
	}
	// All of it, then what the gate mode lets next_task offer: two asks, so the
	// difference is visible rather than assumed.
	all, err := client.ReadyTasks(ctx, store.ReadyAdvisory)
	if err != nil {
		report.Problems = append(report.Problems, "ready: "+err.Error())
		return
	}
	offered, err := client.ReadyTasks(ctx, store.ReadyMode(report.GateMode))
	if err != nil {
		report.Problems = append(report.Problems, "ready: "+err.Error())
		return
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
}

type devmapDoctorPayload struct {
	SearchIndexDamaged *bool  `json:"search_index_damaged"`
	SearchIndexWarning string `json:"search_index_warning"`
}

// inspectDevmapStore runs a strictly read-only `devmap doctor` probe when a
// workspace devmap store exists at `.devcouncil/codeintel/devmap.sqlite`.
// It never creates a store or migrates schemas.
func inspectDevmapStore(parent context.Context, root string, report *doctorReport) {
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	info, err := os.Stat(dbPath)
	if err != nil {
		if os.IsNotExist(err) {
			return
		}
		report.DevmapDB = dbPath
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store %s: %v", dbPath, err))
		return
	}
	if info.IsDir() {
		report.DevmapDB = dbPath
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store %s is a directory, not a file", dbPath))
		return
	}
	report.DevmapDB = dbPath
	bin, err := resolveDevmap(root)
	if err != nil {
		report.Problems = append(report.Problems, "devmap store: "+err.Error())
		return
	}
	ctx, cancel := context.WithTimeout(parent, devmapDoctorBudget)
	defer cancel()
	cmd := exec.CommandContext(ctx, bin, "--json", "--root", root, "--db", dbPath, "doctor")
	proc.ConfigureGroup(cmd)
	cmd.Env = append(os.Environ(), "DEVMAP_AUTOSPAWN=0")
	cmd.WaitDelay = 2 * time.Second
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		detail := strings.TrimSpace(stderr.String())
		if detail == "" {
			detail = err.Error()
		}
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store (%s): %s", dbPath, detail))
		return
	}
	var payload devmapDoctorPayload
	if err := json.Unmarshal(stdout.Bytes(), &payload); err != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap doctor output unreadable: %v", err))
		return
	}
	damaged := payload.SearchIndexDamaged != nil && *payload.SearchIndexDamaged
	if damaged {
		report.DevmapSearchIndexDamaged = true
	}
	warning := strings.TrimSpace(payload.SearchIndexWarning)
	if damaged || warning != "" {
		if warning == "" {
			warning = "the full-text index (`nodes_fts`) is damaged; rebuild it with `devmap repair --fts`"
		}
		report.Problems = append(report.Problems, "devmap search index: "+warning)
	}
}

func printDoctor(r doctorReport) {
	console.Printf("task store:   %s (%s)\n", r.WorkbenchDB, r.DBOrigin)
	if r.DevmapDB != "" {
		console.Printf("devmap store: %s\n", r.DevmapDB)
	}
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
	for _, p := range r.Problems {
		console.Printf("problem:      %s\n", p)
	}
}
