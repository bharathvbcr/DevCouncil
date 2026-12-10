package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
)

const doctorHelp = `devcouncil doctor — which store next_task reads, and what it holds

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, and how many
ready items it holds: all of them, and how many next_task would offer under the
gate mode in force (a task with a blocking gap is not offered under enforce).
Also inspects component receipts (components.json), PATH shadowing across
canonical names and aliases, DevCouncil domain skills, and .devcouncil-agents.json
drift without mutating any files or databases.
Exits 1 when the store cannot be read.

--mcp also starts each MCP server an agent here is given (this host's
"devcouncil mcp" and "devmap mcp"), runs initialize and tools/list under a
bound, and reports how long each took and whether this host's server
advertises exactly the tools this binary serves. A server that could not be
started is reported not_run, never ok, and either one exits 1. When MCP calls
fail, "devcouncil tool call" answers the devcouncil_* tools from the shell.
`

// componentReceiptsReport summarizes components.json under the install prefix.
type componentReceiptsReport struct {
	Prefix          string                           `json:"prefix"`
	Installed       map[string]components.InstallRec `json:"installed,omitempty"`
	MissingBinaries []string                         `json:"missing_binaries,omitempty"`
	ReceiptError    string                           `json:"receipt_error,omitempty"`
}

// pathShadowReport records a canonical binary or alias that resolves to more
// than one distinct executable on PATH, or is shadowed ahead of the receipt binary.
type pathShadowReport struct {
	Component string   `json:"component"`
	Name      string   `json:"name"`
	Resolved  string   `json:"resolved"`
	Shadowed  []string `json:"shadowed"`
	Note      string   `json:"note,omitempty"`
}

// assetDriftReport summarizes read-only drift for managed domain skills or
// Antigravity agent definitions.
type assetDriftReport struct {
	Status  string   `json:"status"` // "ok", "drift", "not_installed", "corrupt"
	Receipt string   `json:"receipt"`
	Missing []string `json:"missing,omitempty"`
	Drifted []string `json:"drifted,omitempty"`
	Error   string   `json:"error,omitempty"`
}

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
	// Extended read-only install/asset health diagnostics.
	Components    *componentReceiptsReport `json:"components,omitempty"`
	PathShadowing []pathShadowReport       `json:"path_shadowing,omitempty"`
	DomainSkills  *assetDriftReport        `json:"domain_skills,omitempty"`
	Agents        *assetDriftReport        `json:"agents,omitempty"`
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
	attachInstallDiagnostics(&report, root, components.DefaultPrefix(), os.Getenv("PATH"))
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

func attachInstallDiagnostics(report *doctorReport, root, prefix, pathEnv string) {
	receipts := inspectComponentReceipts(prefix)
	report.Components = receipts
	if receipts.ReceiptError != "" {
		report.Warnings = append(report.Warnings, "component receipts: "+receipts.ReceiptError)
	}
	for _, missing := range receipts.MissingBinaries {
		report.Warnings = append(report.Warnings, "component receipt missing binary: "+missing)
	}

	shadows := inspectPathShadowing(pathEnv, receipts.Installed)
	report.PathShadowing = shadows
	for _, s := range shadows {
		report.Warnings = append(report.Warnings, fmt.Sprintf("PATH shadowing for %s (%s): %s shadows %s",
			s.Name, s.Component, s.Resolved, strings.Join(s.Shadowed, ", ")))
	}

	domainSkills := inspectDomainSkillsDrift(root)
	report.DomainSkills = domainSkills
	switch domainSkills.Status {
	case "corrupt":
		report.Warnings = append(report.Warnings, "domain skills receipt corrupt: "+domainSkills.Error)
	case "drift":
		report.Warnings = append(report.Warnings, fmt.Sprintf("domain skills drift: %d missing, %d modified (run `devcouncil skills install`)",
			len(domainSkills.Missing), len(domainSkills.Drifted)))
	}

	agentDrift := inspectAgentsDrift(root)
	report.Agents = agentDrift
	switch agentDrift.Status {
	case "corrupt":
		report.Warnings = append(report.Warnings, "agents receipt corrupt: "+agentDrift.Error)
	case "drift":
		report.Warnings = append(report.Warnings, fmt.Sprintf("agents drift: %d missing, %d modified (run `devcouncil integrate antigravity`)",
			len(agentDrift.Missing), len(agentDrift.Drifted)))
	}
}

func inspectComponentReceipts(prefix string) *componentReceiptsReport {
	out := &componentReceiptsReport{Prefix: prefix}
	st, err := components.LoadState(prefix)
	if err != nil {
		out.ReceiptError = err.Error()
		return out
	}
	if len(st.Installed) > 0 {
		out.Installed = st.Installed
		ids := make([]string, 0, len(st.Installed))
		for id := range st.Installed {
			ids = append(ids, id)
		}
		slices.Sort(ids)
		for _, id := range ids {
			rec := st.Installed[id]
			if rec.Binary == "" {
				continue
			}
			if _, err := os.Stat(rec.Binary); err != nil {
				out.MissingBinaries = append(out.MissingBinaries, fmt.Sprintf("%s (%s)", id, rec.Binary))
			}
		}
	}
	return out
}

func inspectPathShadowing(pathEnv string, installed map[string]components.InstallRec) []pathShadowReport {
	dirs := filepath.SplitList(pathEnv)
	var reports []pathShadowReport
	for _, c := range components.Catalog {
		names := append([]string{c.Binary}, c.Aliases...)
		rec, hasRec := installed[c.ID]
		recReal := ""
		if hasRec && rec.Binary != "" {
			if r, err := filepath.EvalSymlinks(rec.Binary); err == nil {
				recReal = r
			} else {
				recReal = filepath.Clean(rec.Binary)
			}
		}
		for _, name := range names {
			matches := findAllOnPath(dirs, name)
			if len(matches) == 0 {
				continue
			}
			first := matches[0]
			var shadowed []string
			seenReal := map[string]bool{first.real: true}
			for _, m := range matches[1:] {
				if !seenReal[m.real] {
					seenReal[m.real] = true
					shadowed = append(shadowed, m.path)
				}
			}
			note := ""
			if recReal != "" && !sameExecutable(first.real, recReal) {
				if _, err := os.Stat(rec.Binary); err == nil && !seenReal[recReal] {
					shadowed = append(shadowed, rec.Binary)
					note = "recorded install is shadowed by an earlier PATH entry"
				} else if len(shadowed) > 0 {
					note = "multiple distinct executables on PATH"
				}
			} else if len(shadowed) > 0 {
				note = "multiple distinct executables on PATH"
			}
			if len(shadowed) > 0 {
				reports = append(reports, pathShadowReport{
					Component: c.ID,
					Name:      name,
					Resolved:  first.path,
					Shadowed:  shadowed,
					Note:      note,
				})
			}
		}
	}
	return reports
}

type pathHit struct {
	path string
	real string
}

func findAllOnPath(dirs []string, name string) []pathHit {
	candidates := []string{name}
	if runtime.GOOS == "windows" && !strings.HasSuffix(strings.ToLower(name), ".exe") {
		candidates = []string{name + ".exe", name}
	}
	var hits []pathHit
	seenPath := map[string]bool{}
	for _, dir := range dirs {
		if strings.TrimSpace(dir) == "" {
			continue
		}
		for _, cand := range candidates {
			full := filepath.Clean(filepath.Join(dir, cand))
			if seenPath[full] {
				continue
			}
			info, err := os.Stat(full)
			if err != nil || info.IsDir() {
				continue
			}
			if runtime.GOOS != "windows" && info.Mode()&0o111 == 0 {
				continue
			}
			seenPath[full] = true
			realPath := full
			if resolved, err := filepath.EvalSymlinks(full); err == nil {
				realPath = resolved
			}
			hits = append(hits, pathHit{path: full, real: realPath})
			break
		}
	}
	return hits
}

func sameExecutable(a, b string) bool {
	if runtime.GOOS == "windows" {
		return strings.EqualFold(filepath.Clean(a), filepath.Clean(b))
	}
	return filepath.Clean(a) == filepath.Clean(b)
}

func inspectDomainSkillsDrift(root string) *assetDriftReport {
	receiptPath := filepath.Join(root, ".devcouncil-skills.json")
	out := &assetDriftReport{Status: "not_installed", Receipt: receiptPath}
	raw, err := os.ReadFile(receiptPath)
	if err != nil {
		if os.IsNotExist(err) {
			return out
		}
		out.Status = "corrupt"
		out.Error = err.Error()
		return out
	}
	var parsed struct {
		Schema int               `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		out.Status = "corrupt"
		out.Error = fmt.Sprintf("invalid JSON: %v", err)
		return out
	}
	destSet := map[string]bool{}
	for rel := range parsed.Files {
		parts := strings.Split(filepath.ToSlash(rel), "/")
		if len(parts) >= 3 && parts[len(parts)-1] == "SKILL.md" {
			destSet[strings.Join(parts[:len(parts)-2], "/")] = true
		}
	}
	dests := make([]string, 0, len(destSet))
	for d := range destSet {
		dests = append(dests, d)
	}
	slices.Sort(dests)
	if len(dests) == 0 {
		out.Status = "ok"
		return out
	}
	embedded, err := skills.Embedded.Load()
	if err != nil {
		out.Status = "corrupt"
		out.Error = err.Error()
		return out
	}
	for _, dest := range dests {
		for _, sk := range embedded {
			rel := filepath.ToSlash(filepath.Join(dest, sk.Name, "SKILL.md"))
			full := filepath.Join(root, filepath.FromSlash(rel))
			onDisk, err := os.ReadFile(full)
			if err != nil {
				if os.IsNotExist(err) {
					out.Missing = append(out.Missing, rel)
				} else {
					out.Drifted = append(out.Drifted, rel)
				}
				continue
			}
			if !bytes.Equal(onDisk, sk.Content) {
				out.Drifted = append(out.Drifted, rel)
			}
		}
	}
	if len(out.Missing) > 0 || len(out.Drifted) > 0 {
		out.Status = "drift"
	} else {
		out.Status = "ok"
	}
	return out
}

func inspectAgentsDrift(root string) *assetDriftReport {
	receiptPath := filepath.Join(root, ".devcouncil-agents.json")
	out := &assetDriftReport{Status: "not_installed", Receipt: receiptPath}
	raw, err := os.ReadFile(receiptPath)
	if err != nil {
		if os.IsNotExist(err) {
			return out
		}
		out.Status = "corrupt"
		out.Error = err.Error()
		return out
	}
	var parsed struct {
		Schema int               `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		out.Status = "corrupt"
		out.Error = fmt.Sprintf("invalid JSON: %v", err)
		return out
	}
	lib, err := agents.Load()
	if err != nil {
		out.Status = "corrupt"
		out.Error = err.Error()
		return out
	}
	checkFile := func(rel string, want []byte) {
		full := filepath.Join(root, filepath.FromSlash(rel))
		onDisk, err := os.ReadFile(full)
		if err != nil {
			if os.IsNotExist(err) {
				out.Missing = append(out.Missing, rel)
			} else {
				out.Drifted = append(out.Drifted, rel)
			}
			return
		}
		if !bytes.Equal(onDisk, want) {
			out.Drifted = append(out.Drifted, rel)
		}
	}
	for _, a := range lib.Agents {
		checkFile(fmt.Sprintf(".agents/agents/%s/agent.md", a.Name), a.Content)
	}
	for _, r := range lib.Rules {
		checkFile(fmt.Sprintf(".agents/rules/%s.md", r.Name), r.Content)
	}
	if len(out.Missing) > 0 || len(out.Drifted) > 0 {
		out.Status = "drift"
	} else {
		out.Status = "ok"
	}
	return out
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
	if r.Components != nil {
		switch {
		case r.Components.ReceiptError != "":
			console.Printf("components:   error (%s)\n", r.Components.ReceiptError)
		case len(r.Components.Installed) == 0:
			console.Printf("components:   none recorded under %s\n", r.Components.Prefix)
		default:
			console.Printf("components:   %d recorded under %s (%d missing on disk)\n",
				len(r.Components.Installed), r.Components.Prefix, len(r.Components.MissingBinaries))
		}
	}
	for _, s := range r.PathShadowing {
		console.Printf("shadowing:    %s (%s) -> %s shadows %s\n",
			s.Name, s.Component, s.Resolved, strings.Join(s.Shadowed, ", "))
	}
	if r.DomainSkills != nil {
		console.Printf("skills:       %s\n", r.DomainSkills.Status)
	}
	if r.Agents != nil {
		console.Printf("agents:       %s\n", r.Agents.Status)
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
