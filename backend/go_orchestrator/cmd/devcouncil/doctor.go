package main

import (
	"context"
	"fmt"
	"os"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
)

const doctorHelp = `devcouncil doctor — which store next_task reads, and what it holds

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR] [--devmap-bin PATH]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, how many
ready items it holds, and any duplicate Claude MCP or project skill warnings
reported by ` + "`devmap doctor --json`" + `. Exits 1 when the store cannot be
read or when integration warnings are present.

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
	ReadyItems                      int      `json:"ready_items"`
	Offered                         int      `json:"offered_by_next_task"`
	Blocked                         int      `json:"blocked_by_gaps"`
	NextTask                        string   `json:"next_task,omitempty"`
	DuplicateMCPRegistrationWarning string   `json:"duplicate_mcp_registration_warning,omitempty"`
	DuplicateClaudeSkillsWarning    string   `json:"duplicate_claude_skills_warning,omitempty"`
	Problems                        []string `json:"problems,omitempty"`
	// MCP is present only under --mcp.
	MCP []mcpProbe `json:"mcp,omitempty"`
}

func runDoctor(args []string) int {
	jsonOut := false
	probeMCP := false
	root := ""
	devmapBin := ""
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
		case "--devmap-bin":
			i++
			if i >= len(args) {
				console.Errorln("--devmap-bin needs a path")
				return 2
			}
			devmapBin = args[i]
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
	inspectDevmapDoctor(console.Context(), root, devmapBin, &report)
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

// inspectDevmapDoctor queries `devmap --root <root> doctor --json` when devmap
// is available and surfaces duplicate MCP registration and duplicate Claude
// project skill warnings as doctor problems.
func inspectDevmapDoctor(ctx context.Context, root, devmapBin string, report *doctorReport) {
	bin, err := devmap.ResolveOutside(devmapBin, root)
	if err != nil {
		if devmapBin != "" {
			report.Problems = append(report.Problems, fmt.Sprintf("devmap doctor: %v", err))
			report.OK = false
		}
		return
	}
	client := devmap.New(bin, root)
	doc, err := client.Doctor(ctx)
	if err != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap doctor: %v", err))
		report.OK = false
		return
	}
	if doc.DuplicateMCPRegistrationWarning != nil && strings.TrimSpace(*doc.DuplicateMCPRegistrationWarning) != "" {
		msg := strings.TrimSpace(*doc.DuplicateMCPRegistrationWarning)
		report.DuplicateMCPRegistrationWarning = msg
		report.Problems = append(report.Problems, msg)
		report.OK = false
	}
	if doc.DuplicateClaudeSkillsWarning != nil && strings.TrimSpace(*doc.DuplicateClaudeSkillsWarning) != "" {
		msg := strings.TrimSpace(*doc.DuplicateClaudeSkillsWarning)
		report.DuplicateClaudeSkillsWarning = msg
		report.Problems = append(report.Problems, msg)
		report.OK = false
	}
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
	for _, p := range r.Problems {
		console.Printf("problem:      %s\n", p)
	}
}
