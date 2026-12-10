package main

import (
	"bytes"
	"context"
	"encoding/json"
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
	ReadyItems         int      `json:"ready_items"`
	Offered            int      `json:"offered_by_next_task"`
	Blocked            int      `json:"blocked_by_gaps"`
	NextTask           string   `json:"next_task,omitempty"`
	DevmapStore        string   `json:"devmap_store,omitempty"`
	DevmapFTSStore     string   `json:"devmap_fts_store,omitempty"`
	SearchIndexDamaged bool     `json:"search_index_damaged,omitempty"`
	Problems           []string `json:"problems,omitempty"`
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
	inspectDevmapStore(console.Context(), root, &report)
	if probeMCP {
		report.MCP = probeMCPServers(console.Context(), root)
		for _, p := range report.MCP {
			if p.Status != "ok" {
				report.Problems = append(report.Problems, fmt.Sprintf("mcp %s: %s: %s", p.Server, p.Status, p.Reason))
				report.OK = false
			}
		}
	}
	report.OK = report.OK && len(report.Problems) == 0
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

type devmapDoctorPayload struct {
	StorePath          string `json:"store_path"`
	FTSStorePath       string `json:"fts_store_path"`
	StoreWarning       string `json:"store_warning"`
	SearchIndexDamaged bool   `json:"search_index_damaged"`
	SearchIndexWarning string `json:"search_index_warning"`
	SchemaVersion      *int   `json:"schema_version"`
	ExpectedSchema     *int   `json:"expected_schema_version"`
}

var sqliteFileHeader = []byte("SQLite format 3\x00")

// resolveDevmapStorePaths finds an existing devmap store and its sibling FTS
// sidecar under root without creating any files or directories.
// Follows DevMap's state-directory precedence: DEVMAP_HOME, then `.devmap`,
// then the legacy `.devcouncil` layout.
func resolveDevmapStorePaths(root string) (dbPath, ftsPath string, present bool, inspectErr error) {
	var candidates []string
	if home := strings.TrimSpace(os.Getenv("DEVMAP_HOME")); home != "" {
		candidates = append(candidates, filepath.Join(home, "codeintel", "devmap.sqlite"))
	}
	candidates = append(candidates,
		filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite"),
		filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite"),
	)
	for _, db := range candidates {
		fts := filepath.Join(filepath.Dir(db), "devmap.fts.sqlite")
		_, dbErr := os.Lstat(db)
		_, ftsErr := os.Lstat(fts)
		if dbErr == nil || ftsErr == nil {
			return db, fts, true, nil
		}
		if dbErr != nil && !os.IsNotExist(dbErr) {
			return db, fts, true, fmt.Errorf("cannot inspect devmap store at %s: %w", db, dbErr)
		}
		if ftsErr != nil && !os.IsNotExist(ftsErr) {
			return db, fts, true, fmt.Errorf("cannot inspect devmap search index at %s: %w", fts, ftsErr)
		}
	}
	return "", "", false, nil
}

// inspectDevmapStore inspects devmap.sqlite and its sibling devmap.fts.sqlite
// strictly read-only (never creating or migrating either database) and records
// any store or search-index damage in report.Problems.
func inspectDevmapStore(ctx context.Context, root string, report *doctorReport) {
	dbPath, ftsPath, present, inspectErr := resolveDevmapStorePaths(root)
	if !present {
		return
	}
	report.DevmapStore = dbPath
	report.DevmapFTSStore = ftsPath
	if inspectErr != nil {
		report.Problems = append(report.Problems, inspectErr.Error())
		report.OK = false
		return
	}

	bin, err := proc.ResolveComponent("devmap", root, proc.EnvOverride("DEVMAP_BIN"))
	if err == nil && bin != "" {
		probeCtx, cancel := context.WithTimeout(ctx, 15*time.Second)
		defer cancel()
		cmd := exec.CommandContext(probeCtx, bin, "--json", "--root", root, "--db", dbPath, "doctor")
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		if runErr := cmd.Run(); runErr != nil {
			detail := strings.TrimSpace(stderr.String())
			if detail == "" {
				detail = runErr.Error()
			}
			report.Problems = append(report.Problems, fmt.Sprintf("devmap doctor failed on %s: %s", dbPath, detail))
			report.OK = false
			return
		}
		var payload devmapDoctorPayload
		if decErr := json.Unmarshal(stdout.Bytes(), &payload); decErr != nil {
			report.Problems = append(report.Problems, fmt.Sprintf("devmap doctor returned invalid JSON: %v", decErr))
			report.OK = false
			return
		}
		if payload.StoreWarning != "" {
			report.Problems = append(report.Problems, "devmap store: "+payload.StoreWarning)
			report.OK = false
		} else if payload.SchemaVersion == nil {
			// Discovery saw at least the sidecar on disk, so a missing primary
			// devmap.sqlite is an inconsistent store state rather than an absent store.
			report.Problems = append(report.Problems, fmt.Sprintf("devmap store: primary store missing at %s while sidecar exists at %s; run `devmap build`", dbPath, ftsPath))
			report.OK = false
		}
		if payload.SearchIndexDamaged || payload.SearchIndexWarning != "" {
			report.SearchIndexDamaged = true
			msg := payload.SearchIndexWarning
			if msg == "" {
				msg = fmt.Sprintf("the full-text search index at %s is damaged; run `devmap repair --fts`", ftsPath)
			}
			report.Problems = append(report.Problems, "devmap search index: "+msg)
			report.OK = false
		}
		return
	}

	// Read-only header fallback when the devmap binary is unavailable.
	if dbErr := checkSQLiteHeaderReadOnly(dbPath); dbErr != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store at %s: %v", dbPath, dbErr))
		report.OK = false
	}
	if _, err := os.Stat(ftsPath); os.IsNotExist(err) {
		report.SearchIndexDamaged = true
		report.Problems = append(report.Problems, fmt.Sprintf("devmap search index: missing at %s; run `devmap repair --fts`", ftsPath))
		report.OK = false
	} else if ftsErr := checkSQLiteHeaderReadOnly(ftsPath); ftsErr != nil {
		report.SearchIndexDamaged = true
		report.Problems = append(report.Problems, fmt.Sprintf("devmap search index at %s: %v; run `devmap repair --fts`", ftsPath, ftsErr))
		report.OK = false
	}
}

func checkSQLiteHeaderReadOnly(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	buf := make([]byte, len(sqliteFileHeader))
	n, err := f.Read(buf)
	if err != nil || n < len(sqliteFileHeader) || !bytes.Equal(buf, sqliteFileHeader) {
		return fmt.Errorf("not a valid SQLite database file")
	}
	return nil
}
