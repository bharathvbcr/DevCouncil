package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
)

const doctorHelp = `devcouncil doctor — check task store, install manifest, and component health

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR] [--prefix DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened read-only, the gate mode,
and how many ready items it holds. Also validates $PREFIX/share/devcouncil/
install-manifest.json against binaries, aliases, plugins, and workspace files
on disk without mutating any state, and incorporates read-only warnings from
` + "`devmap doctor --json`" + ` when devmap is installed.
Exits 1 when the store cannot be read or manifest drift is detected.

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
	ReadyItems     int      `json:"ready_items"`
	Offered        int      `json:"offered_by_next_task"`
	Blocked        int      `json:"blocked_by_gaps"`
	NextTask       string   `json:"next_task,omitempty"`
	ManifestPath   string   `json:"manifest_path,omitempty"`
	ManifestStatus string   `json:"manifest_status,omitempty"`
	ManifestDiffs  []string `json:"manifest_diffs,omitempty"`
	DevmapWarnings []string `json:"devmap_warnings,omitempty"`
	Problems       []string `json:"problems,omitempty"`
	// MCP is present only under --mcp.
	MCP []mcpProbe `json:"mcp,omitempty"`
}

func runDoctor(args []string) int {
	jsonOut := false
	probeMCP := false
	root := ""
	prefix := ""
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
		case "--prefix":
			if i+1 >= len(args) {
				console.Errorf("--prefix requires a directory argument\n")
				return 2
			}
			i++
			prefix = args[i]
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
	if prefix == "" {
		prefix = components.DefaultPrefix()
	}
	report := inspectStore(root)
	inspectManifest(&report, prefix, root)
	inspectDevmapDoctor(console.Context(), &report, prefix, root)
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

// inspectManifest validates install-manifest.json strictly read-only against
// binaries, aliases, plugins, and workspace managed files on disk.
func inspectManifest(report *doctorReport, prefix, root string) {
	if prefix == "" {
		return
	}
	mPath := components.ManifestPath(prefix)
	legacyPath := filepath.Join(prefix, "share", "devcouncil", "components.json")
	_, mErr := os.Stat(mPath)
	_, lErr := os.Stat(legacyPath)
	if os.IsNotExist(mErr) && os.IsNotExist(lErr) {
		report.ManifestPath = mPath
		report.ManifestStatus = "absent"
		return
	}
	report.ManifestPath = mPath

	m, err := components.LoadManifest(prefix)
	if err != nil {
		report.ManifestStatus = "error"
		report.Problems = append(report.Problems, "install manifest: "+err.Error())
		report.OK = false
		return
	}

	var diffs []string
	binNames := make([]string, 0, len(m.Binaries))
	for name := range m.Binaries {
		binNames = append(binNames, name)
	}
	sort.Strings(binNames)
	binDir := filepath.Join(prefix, "bin")
	ext := ""
	if runtime.GOOS == "windows" {
		ext = ".exe"
	}
	for _, name := range binNames {
		rec := m.Binaries[name]
		if _, err := os.Stat(rec.Path); err != nil {
			diffs = append(diffs, fmt.Sprintf("binary %s: missing at %s", name, rec.Path))
			continue
		}
		if rec.SHA256 != "" {
			actual, err := components.FileSHA256(rec.Path)
			if err != nil {
				diffs = append(diffs, fmt.Sprintf("binary %s: cannot hash %s: %v", name, rec.Path, err))
			} else if actual != rec.SHA256 {
				diffs = append(diffs, fmt.Sprintf("binary %s: sha256 mismatch at %s (expected %s, got %s)", name, rec.Path, rec.SHA256, actual))
			}
		}
		for _, alias := range rec.Aliases {
			aliasPath := filepath.Join(binDir, alias+ext)
			if _, err := os.Lstat(aliasPath); err != nil {
				diffs = append(diffs, fmt.Sprintf("binary %s: missing alias %s", name, aliasPath))
			}
		}
	}

	pluginKeys := make([]string, 0, len(m.Plugins))
	for k := range m.Plugins {
		pluginKeys = append(pluginKeys, k)
	}
	sort.Strings(pluginKeys)
	for _, k := range pluginKeys {
		rec := m.Plugins[k]
		if info, err := os.Stat(rec.Dir); err != nil || !info.IsDir() {
			diffs = append(diffs, fmt.Sprintf("plugin %s: missing directory %s", rec.Profile, rec.Dir))
			continue
		}
		if rec.ContentSHA256 != "" {
			actual, err := components.ComputePluginContentSHA256(rec.Dir)
			if err != nil {
				diffs = append(diffs, fmt.Sprintf("plugin %s: cannot hash %s: %v", rec.Profile, rec.Dir, err))
			} else if actual != rec.ContentSHA256 {
				diffs = append(diffs, fmt.Sprintf("plugin %s: content digest mismatch at %s (expected %s, got %s)", rec.Profile, rec.Dir, rec.ContentSHA256, actual))
			}
		}
	}

	absRoot, err := filepath.Abs(root)
	if err != nil {
		absRoot = root
	}
	if ws, ok := m.Workspaces[absRoot]; ok {
		skillKeys := make([]string, 0, len(ws.SkillsHashes))
		for rel := range ws.SkillsHashes {
			skillKeys = append(skillKeys, rel)
		}
		sort.Strings(skillKeys)
		for _, rel := range skillKeys {
			expected := ws.SkillsHashes[rel]
			actual, err := components.FileSHA256(filepath.Join(absRoot, filepath.FromSlash(rel)))
			if err != nil {
				diffs = append(diffs, fmt.Sprintf("workspace skill %s: missing", rel))
			} else if actual != expected {
				diffs = append(diffs, fmt.Sprintf("workspace skill %s: sha256 mismatch", rel))
			}
		}

		agentKeys := make([]string, 0, len(ws.AgentsHashes))
		for rel := range ws.AgentsHashes {
			agentKeys = append(agentKeys, rel)
		}
		sort.Strings(agentKeys)
		for _, rel := range agentKeys {
			expected := ws.AgentsHashes[rel]
			actual, err := components.FileSHA256(filepath.Join(absRoot, filepath.FromSlash(rel)))
			if err != nil {
				diffs = append(diffs, fmt.Sprintf("workspace agent %s: missing", rel))
			} else if actual != expected {
				diffs = append(diffs, fmt.Sprintf("workspace agent %s: sha256 mismatch", rel))
			}
		}
	}

	if len(diffs) == 0 {
		report.ManifestStatus = "ok"
		return
	}
	report.ManifestStatus = "drifted"
	report.ManifestDiffs = diffs
	report.Problems = append(report.Problems, fmt.Sprintf("install manifest drifted (%d item(s)); run `devcouncil converge`", len(diffs)))
	report.OK = false
}

// inspectDevmapDoctor invokes `devmap doctor --json` read-only when devmap is
// installed in the prefix, surfacing binary skew, plugin warnings, and host
// config defects in the unified report.
func inspectDevmapDoctor(ctx context.Context, report *doctorReport, prefix, root string) {
	ext := ""
	if runtime.GOOS == "windows" {
		ext = ".exe"
	}
	devmapBin := filepath.Join(prefix, "bin", "devmap"+ext)
	if _, err := os.Stat(devmapBin); err != nil {
		return
	}
	runCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	cmd := exec.CommandContext(runCtx, devmapBin, "doctor", "--json", "--project-root", root)
	cmd.Env = append(os.Environ(), "DEVCOUNCIL_PREFIX="+prefix)
	out, err := cmd.Output()
	if err != nil {
		return
	}
	var payload map[string]any
	if err := json.Unmarshal(out, &payload); err != nil {
		return
	}
	warningKeys := []string{
		"binary_skew_warning",
		"missing_binary_warning",
		"plugin_warning",
		"host_command_defect_warning",
		"duplicate_mcp_registration_warning",
		"skills_receipt_warning",
	}
	for _, key := range warningKeys {
		if raw, ok := payload[key]; ok {
			if msg, ok := raw.(string); ok && strings.TrimSpace(msg) != "" {
				report.DevmapWarnings = append(report.DevmapWarnings, key+": "+msg)
			}
		}
	}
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
	if r.ManifestStatus != "" {
		console.Printf("manifest:     %s (%s)\n", r.ManifestStatus, r.ManifestPath)
		for _, d := range r.ManifestDiffs {
			console.Printf("manifest diff:%s\n", " "+d)
		}
	}
	for _, w := range r.DevmapWarnings {
		console.Printf("devmap warn:  %s\n", w)
	}
	for _, p := range r.Problems {
		console.Printf("problem:      %s\n", p)
	}
}
