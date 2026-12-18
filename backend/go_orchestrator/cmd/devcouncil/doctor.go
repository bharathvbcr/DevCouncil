package main

import (
	"bytes"
	"context"
	"encoding/json/jsontext"
	json "encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/components"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

// devmapDoctorBudget bounds the read-only `devmap --root <root> doctor --json`
// subprocess that supplies host configuration diagnostics.
const devmapDoctorBudget = 20 * time.Second

// devmapDoctorMaxStdout caps the JSON output buffered from `devmap doctor --json`
// so a misbehaving subprocess cannot exhaust memory before the timeout fires.
const devmapDoctorMaxStdout = 1 << 20 // 1 MiB

// devmapStoreDoctorBudget bounds the read-only `devmap doctor` probe of the
// workspace devmap store (search-index integrity).
const devmapStoreDoctorBudget = 15 * time.Second

const doctorHelp = `devcouncil doctor — which store next_task reads, and what it holds

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, and how many
ready items it holds: all of them, and how many next_task would offer under the
gate mode in force (a task with a blocking gap is not offered under enforce).
Also delegates read-only host configuration checks to "devmap --root DIR doctor
--json" under a timeout and surfaces missing-binary, skew, host command defect,
duplicate MCP registration and duplicate Claude project skill warnings; the
two duplicate warnings also fail doctor (remedy: "devcouncil integrate claude
--apply --retire-duplicates"). Also inspects component receipts
(components.json), PATH shadowing across canonical names and aliases,
DevCouncil domain skills, and .devcouncil-agents.json drift without mutating
any files or databases. Exits 1 when the store cannot be read or host checks
cannot run (under --mcp, an absent default task store is noted without failing
when all MCP probes pass; an explicit workbench.db that is missing or
unreadable still exits 1).

--mcp also starts each MCP server an agent here is given (this host's
"devcouncil mcp" and "devmap mcp"), runs initialize and tools/list under a
bound, and reports how long each took and whether this host's server
advertises exactly the tools this binary serves. A server that could not be
started is reported not_run, never ok, and either one exits 1. When MCP calls
fail, "devcouncil tool call" answers the devcouncil_* tools from the shell.
`

// hostConfigReport holds the host-configuration warnings returned by
// `devmap --root <root> doctor --json`.
type hostConfigReport struct {
	MissingBinaryWarning            string `json:"missing_binary_warning,omitempty"`
	BinarySkewWarning               string `json:"binary_skew_warning,omitempty"`
	HostCommandDefectWarning        string `json:"host_command_defect_warning,omitempty"`
	DuplicateMCPRegistrationWarning string `json:"duplicate_mcp_registration_warning,omitempty"`
	DuplicateSkillsWarning          string `json:"duplicate_skills_warning,omitempty"`
	SkillsReceiptWarning            string `json:"skills_receipt_warning,omitempty"`
	PluginWarning                   string `json:"plugin_warning,omitempty"`
}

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
	ReadyItems               int      `json:"ready_items"`
	Offered                  int      `json:"offered_by_next_task"`
	Blocked                  int      `json:"blocked_by_gaps"`
	NextTask                 string   `json:"next_task,omitempty"`
	DevmapDB                 string   `json:"devmap_db,omitempty"`
	DevmapSearchIndexDamaged bool     `json:"devmap_search_index_damaged,omitempty"`
	Problems                 []string `json:"problems,omitempty"`
	// HostConfig and HostWarnings carry host-configuration diagnostics
	// delegated to `devmap --root <root> doctor --json`.
	HostConfig        *hostConfigReport  `json:"host_config,omitempty"`
	HostWarnings      []string           `json:"host_warnings,omitempty"`
	DevmapDiagnostics []devmapDiagnostic `json:"devmap_diagnostics,omitempty"`
	Warnings          []string           `json:"warnings,omitempty"`
	// MCP is present only under --mcp.
	MCP []mcpProbe `json:"mcp,omitempty"`
	// storeAbsent is true when --mcp tolerated an absent default task store.
	storeAbsent bool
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
	ctx := console.Context()
	report := inspectLocalStore(ctx, root, probeMCP)
	checkDevmapStorePath(root, &report)
	env, devmapErr := runDevmapDoctor(ctx, root, devmapDoctorBudget)
	if devmapErr != nil {
		report.Problems = append(report.Problems, "host config: "+devmapErr.Error())
	} else {
		applyDevmapDoctorEnvelope(env, &report)
	}
	report.OK = len(report.Problems) == 0
	attachInstallDiagnostics(&report, root, components.DefaultPrefix(), os.Getenv("PATH"))
	if probeMCP {
		var inv *devmapDoctorInventory
		if env != nil {
			inv = env.mcpInventory()
		}
		report.MCP = probeMCPServers(ctx, root, inv)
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

// devmapDiagnostic mirrors the canonical typed diagnostic entry emitted under
// `diagnostics` by `devmap doctor --json`.
type devmapDiagnostic struct {
	Code     string `json:"code"`
	Severity string `json:"severity"`
	Category string `json:"category"`
	Message  string `json:"message"`
	Remedy   string `json:"remedy,omitempty"`
}

// devmapDoctorEnvelope is the full typed contract unmarshaled from a single
// `devmap --root <root> doctor --json` invocation.
type devmapDoctorEnvelope struct {
	SearchIndexDamaged *bool    `json:"search_index_damaged"`
	SearchIndexWarning *string  `json:"search_index_warning"`
	MissingIndexes     []string `json:"missing_indexes"`
	StoreIndexWarning  *string  `json:"store_index_warning"`

	MissingBinaryWarning            *string `json:"missing_binary_warning"`
	BinarySkewWarning               *string `json:"binary_skew_warning"`
	HostCommandDefectWarning        *string `json:"host_command_defect_warning"`
	DuplicateMCPRegistrationWarning *string `json:"duplicate_mcp_registration_warning"`
	DuplicateSkillsWarning          *string `json:"duplicate_skills_warning"`
	SkillsReceiptWarning            *string `json:"skills_receipt_warning"`
	PluginWarning                   *string `json:"plugin_warning"`

	Diagnostics    []devmapDiagnostic `json:"diagnostics"`
	hasDiagnostics bool

	Git *struct {
		Warning *string `json:"warning"`
		Error   *string `json:"error"`
	} `json:"git"`
	Freshness *struct {
		RepoMap *struct {
			Stale  *bool   `json:"stale"`
			Reason *string `json:"reason"`
		} `json:"repo_map"`
		StackedLane *struct {
			Error *string `json:"error"`
		} `json:"stacked_lane"`
	} `json:"freshness"`

	Build struct {
		ID string `json:"id"`
	} `json:"build"`
	HostMCPBinaries struct {
		Devmap     []hostInventoryEntry `json:"devmap"`
		Devcouncil []hostInventoryEntry `json:"devcouncil"`
	} `json:"host_mcp_binaries"`
	Binaries []hostInventoryEntry `json:"binaries"`

	raw map[string]jsontext.Value
}

func (e *devmapDoctorEnvelope) mcpInventory() *devmapDoctorInventory {
	if e == nil {
		return nil
	}
	inv := &devmapDoctorInventory{
		Binaries: e.Binaries,
	}
	inv.Build.ID = e.Build.ID
	inv.HostMCPBinaries.Devmap = e.HostMCPBinaries.Devmap
	inv.HostMCPBinaries.Devcouncil = e.HostMCPBinaries.Devcouncil
	return inv
}

func trimPtr(s *string) string {
	if s == nil {
		return ""
	}
	return strings.TrimSpace(*s)
}

func parseDevmapDoctorJSON(data []byte) (*devmapDoctorEnvelope, error) {
	var raw map[string]jsontext.Value
	if err := json.Unmarshal(data, &raw); err != nil {
		return nil, fmt.Errorf("devmap doctor returned invalid JSON: %w", err)
	}
	if raw == nil {
		return nil, fmt.Errorf("devmap doctor returned invalid JSON: expected object, got null")
	}
	var env devmapDoctorEnvelope
	if err := json.Unmarshal(data, &env); err != nil {
		return nil, fmt.Errorf("devmap doctor returned invalid JSON: %w", err)
	}
	env.raw = raw
	if diagVal, ok := raw["diagnostics"]; ok && strings.TrimSpace(string(diagVal)) != "null" {
		env.hasDiagnostics = true
	}
	return &env, nil
}

// runDevmapDoctor executes `devmap --root <root> doctor --json` once in
// strictly read-only mode with DEVMAP_AUTOSPAWN=0, bounded stdout, and a
// bounded timeout, returning the full typed envelope.
func runDevmapDoctor(parent context.Context, root string, budget time.Duration) (*devmapDoctorEnvelope, error) {
	bin, err := resolveDevmap(root)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(parent, budget)
	defer cancel()
	// bin is resolved by resolveDevmap (proc.ResolveComponent), which refuses
	// repository-local binaries and invokes devmap directly without a shell.
	// nosemgrep: go.lang.security.audit.dangerous-exec-command
	cmd := exec.CommandContext(ctx, bin, "--root", root, "doctor", "--json")
	proc.ConfigureGroup(cmd)
	cmd.Env = append(os.Environ(), "DEVMAP_AUTOSPAWN=0")
	cmd.WaitDelay = 2 * time.Second
	stdout := &proc.CappedBuffer{Limit: devmapDoctorMaxStdout}
	stderr := &tailBuffer{max: 2048}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return nil, fmt.Errorf("devmap doctor timed out after %s", budget)
	}
	if runErr != nil {
		tail := strings.TrimSpace(stderr.String())
		if tail != "" {
			return nil, fmt.Errorf("devmap doctor failed: %v (%s)", runErr, tail)
		}
		return nil, fmt.Errorf("devmap doctor failed: %v", runErr)
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("devmap doctor output exceeded %d bytes", devmapDoctorMaxStdout)
	}
	return parseDevmapDoctorJSON(stdout.Bytes())
}

// inspectHostConfig runs the resolved `devmap` binary in read-only mode
// (`devmap --root <root> doctor --json`) under a bounded timeout and extracts
// host configuration warnings without duplicating config parsers in Go.
func inspectHostConfig(parent context.Context, root string, budget time.Duration) (*hostConfigReport, []string, error) {
	env, err := runDevmapDoctor(parent, root, budget)
	if err != nil {
		return nil, nil, err
	}
	cfg, warnings := extractHostConfig(env)
	return cfg, warnings, nil
}

func extractHostConfig(env *devmapDoctorEnvelope) (*hostConfigReport, []string) {
	cfg := &hostConfigReport{}
	var warnings []string
	if env == nil {
		return cfg, warnings
	}
	if msg := trimPtr(env.MissingBinaryWarning); msg != "" {
		cfg.MissingBinaryWarning = msg
		warnings = append(warnings, "missing binary: "+msg)
	}
	if msg := trimPtr(env.BinarySkewWarning); msg != "" {
		cfg.BinarySkewWarning = msg
		warnings = append(warnings, "binary skew: "+msg)
	}
	if msg := trimPtr(env.HostCommandDefectWarning); msg != "" {
		cfg.HostCommandDefectWarning = msg
		warnings = append(warnings, "host command defect: "+msg)
	}
	if msg := trimPtr(env.DuplicateMCPRegistrationWarning); msg != "" {
		cfg.DuplicateMCPRegistrationWarning = msg
		warnings = append(warnings, "duplicate MCP registration: "+msg)
	}
	if msg := trimPtr(env.DuplicateSkillsWarning); msg != "" {
		cfg.DuplicateSkillsWarning = msg
		warnings = append(warnings, "duplicate skills: "+msg)
	}
	if msg := trimPtr(env.SkillsReceiptWarning); msg != "" {
		cfg.SkillsReceiptWarning = msg
		warnings = append(warnings, "skills receipt: "+msg)
	}
	if msg := trimPtr(env.PluginWarning); msg != "" {
		cfg.PluginWarning = msg
		warnings = append(warnings, "plugin: "+msg)
	}
	for _, entry := range env.HostMCPBinaries.Devcouncil {
		if entry.Exists == nil || *entry.Exists {
			continue
		}
		p := strings.TrimSpace(entry.Path)
		if p == "" {
			continue
		}
		if src := strings.TrimSpace(entry.Source); src != "" {
			warnings = append(warnings, fmt.Sprintf("missing devcouncil binary: %s (%s); run `devcouncil integrate <host> --apply`", p, src))
		} else {
			warnings = append(warnings, fmt.Sprintf("missing devcouncil binary: %s; run `devcouncil integrate <host> --apply`", p))
		}
	}
	return cfg, warnings
}

func hostConfigDiagnosticCode(code string) (string, bool) {
	switch code {
	case "missing_binary":
		return "missing binary", true
	case "binary_skew":
		return "binary skew", true
	case "host_command_defect":
		return "host command defect", true
	case "duplicate_mcp_registration":
		return "duplicate MCP registration", true
	case "duplicate_skills":
		return "duplicate skills", true
	case "skills_receipt":
		return "skills receipt", true
	case "plugin":
		return "plugin", true
	default:
		return "", false
	}
}

func diagnosticDisplayLabel(code string) string {
	switch code {
	case "git_version":
		return "git"
	case "repo_map_stale":
		return "repo map freshness"
	case "stacked_lane_error":
		return "stacked lane freshness"
	default:
		return strings.ReplaceAll(code, "_", " ")
	}
}

func collectEnvelopeDiagnostics(env *devmapDoctorEnvelope) []devmapDiagnostic {
	if env == nil {
		return nil
	}
	storeIndexMsg := trimPtr(env.StoreIndexWarning)
	searchDamaged := env.SearchIndexDamaged != nil && *env.SearchIndexDamaged
	suppressMissingIndexSearchWarning := storeIndexMsg != "" && len(env.MissingIndexes) > 0 && !searchDamaged

	var out []devmapDiagnostic
	seenCodes := map[string]bool{}

	if env.hasDiagnostics {
		for _, d := range env.Diagnostics {
			d.Message = strings.TrimSpace(d.Message)
			d.Remedy = strings.TrimSpace(d.Remedy)
			if d.Message == "" {
				continue
			}
			if d.Code == "search_index" && suppressMissingIndexSearchWarning {
				continue
			}
			out = append(out, d)
			if d.Code != "" {
				seenCodes[d.Code] = true
			}
		}
	}

	// Fallback / forward-compatibility scan: surface any top-level `*_warning`
	// keys not already covered by `diagnostics` (supports older devmap binaries
	// that omit `diagnostics` as well as newly added `*_warning` fields).
	var warningKeys []string
	for key := range env.raw {
		if strings.HasSuffix(key, "_warning") {
			warningKeys = append(warningKeys, key)
		}
	}
	slices.Sort(warningKeys)
	for _, key := range warningKeys {
		code := strings.TrimSuffix(key, "_warning")
		if seenCodes[code] {
			continue
		}
		if code == "search_index" && suppressMissingIndexSearchWarning {
			continue
		}
		var val *string
		if err := json.Unmarshal(env.raw[key], &val); err != nil {
			continue
		}
		msg := trimPtr(val)
		if msg == "" {
			continue
		}
		severity := "warning"
		category := "general"
		switch code {
		case "store_index", "search_index":
			severity = "error"
			category = "store"
		case "duplicate_mcp_registration":
			severity = "error"
			category = "host"
		case "duplicate_skills":
			severity = "error"
			category = "skills"
		}
		out = append(out, devmapDiagnostic{
			Code:     code,
			Severity: severity,
			Category: category,
			Message:  msg,
		})
		seenCodes[code] = true
	}

	if env.Git != nil {
		if msg := trimPtr(env.Git.Warning); msg != "" && !seenCodes["git_version"] {
			out = append(out, devmapDiagnostic{
				Code:     "git_version",
				Severity: "warning",
				Category: "git",
				Message:  msg,
			})
			seenCodes["git_version"] = true
		}
	}

	if env.Freshness != nil {
		if env.Freshness.RepoMap != nil && env.Freshness.RepoMap.Stale != nil && *env.Freshness.RepoMap.Stale && !seenCodes["repo_map_stale"] {
			msg := trimPtr(env.Freshness.RepoMap.Reason)
			if msg == "" {
				msg = "repo_map.json is stale"
			}
			out = append(out, devmapDiagnostic{
				Code:     "repo_map_stale",
				Severity: "warning",
				Category: "freshness",
				Message:  msg,
				Remedy:   "devmap build",
			})
			seenCodes["repo_map_stale"] = true
		}
		if env.Freshness.StackedLane != nil {
			if msg := trimPtr(env.Freshness.StackedLane.Error); msg != "" && !seenCodes["stacked_lane_error"] {
				out = append(out, devmapDiagnostic{
					Code:     "stacked_lane_error",
					Severity: "warning",
					Category: "freshness",
					Message:  msg,
					Remedy:   "devmap build",
				})
				seenCodes["stacked_lane_error"] = true
			}
		}
	}

	return out
}

func applyDevmapDoctorEnvelope(env *devmapDoctorEnvelope, report *doctorReport) {
	if env == nil {
		return
	}
	hostCfg, hostWarnings := extractHostConfig(env)
	report.HostConfig = hostCfg
	report.HostWarnings = hostWarnings

	// Duplicate Claude MCP registrations and duplicate project skill copies
	// beside an enabled plugin fail doctor, matching `devmap integrate
	// claude --check`; `--retire-duplicates` is the remedy devmap names.
	if hostCfg.DuplicateMCPRegistrationWarning != "" {
		report.Problems = append(report.Problems, "duplicate mcp: "+hostCfg.DuplicateMCPRegistrationWarning)
	}
	if hostCfg.DuplicateSkillsWarning != "" {
		report.Problems = append(report.Problems, "duplicate skills: "+hostCfg.DuplicateSkillsWarning)
	}

	applyDevmapStoreFindings(env, report)

	diagnostics := collectEnvelopeDiagnostics(env)
	if len(diagnostics) > 0 {
		report.DevmapDiagnostics = diagnostics
	}
	for _, d := range diagnostics {
		if d.Code == "store_index" || d.Code == "search_index" {
			continue
		}
		if label, isHost := hostConfigDiagnosticCode(d.Code); isHost {
			// Already surfaced in HostWarnings if present in top-level fields;
			// ensure diagnostics-only payloads also populate HostWarnings.
			entry := label + ": " + d.Message
			if !slices.Contains(report.HostWarnings, entry) {
				report.HostWarnings = append(report.HostWarnings, entry)
			}
			continue
		}
		line := diagnosticDisplayLabel(d.Code) + ": " + d.Message
		if d.Remedy != "" && !strings.Contains(d.Message, d.Remedy) {
			line += fmt.Sprintf(" (remedy: %s)", d.Remedy)
		}
		report.Warnings = append(report.Warnings, line)
	}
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
		report.Warnings = append(report.Warnings, fmt.Sprintf("domain skills drift: %d missing, %d modified (run `devcouncil skills scaffold`)",
			len(domainSkills.Missing), len(domainSkills.Drifted)))
	}

	agentDrift := inspectAgentsDrift(root)
	report.Agents = agentDrift
	switch agentDrift.Status {
	case "corrupt":
		report.Warnings = append(report.Warnings, "agents receipt corrupt: "+agentDrift.Error)
	case "drift":
		report.Warnings = append(report.Warnings, fmt.Sprintf("agents drift: %d missing, %d modified (run `devcouncil integrate antigravity --apply`)",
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

// assetReceiptSchema is the one receipt layout `devmap skills install` and
// `devmap agents install` write, and the only one they accept back.
const assetReceiptSchema = 1

// readAssetReceipt reads an installer receipt the way its writer does and
// returns the files it records. ok is false when there is nothing to compare:
// the receipt is absent (out stays "not_installed") or it is one the installer
// itself refuses (out becomes "corrupt").
//
// The schema and the files object are checked rather than assumed because the
// remedy doctor names for drift is to run the installer again, and the
// installer refuses a receipt whose schema is not 1 or that has no files
// object. Reporting such a receipt as "ok" or as plain drift would send the
// user to a command that cannot succeed.
func readAssetReceipt(out *assetDriftReport) (files map[string]string, ok bool) {
	raw, err := os.ReadFile(out.Receipt)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, false
		}
		out.Status = "corrupt"
		out.Error = err.Error()
		return nil, false
	}
	var parsed struct {
		Schema *int              `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		out.Status = "corrupt"
		out.Error = fmt.Sprintf("invalid JSON: %v", err)
		return nil, false
	}
	switch {
	case parsed.Schema == nil:
		out.Status = "corrupt"
		out.Error = fmt.Sprintf("receipt has no schema (want %d)", assetReceiptSchema)
		return nil, false
	case *parsed.Schema != assetReceiptSchema:
		out.Status = "corrupt"
		out.Error = fmt.Sprintf("unsupported receipt schema %d (want %d)", *parsed.Schema, assetReceiptSchema)
		return nil, false
	case parsed.Files == nil:
		out.Status = "corrupt"
		out.Error = `receipt has no "files" object`
		return nil, false
	}
	return parsed.Files, true
}

func inspectDomainSkillsDrift(root string) *assetDriftReport {
	receiptPath := filepath.Join(root, ".devcouncil-skills.json")
	out := &assetDriftReport{Status: "not_installed", Receipt: receiptPath}
	files, ok := readAssetReceipt(out)
	if !ok {
		return out
	}
	if len(files) == 0 {
		out.Status = "ok"
		return out
	}
	embedded, err := skills.Embedded.Load()
	if err != nil {
		out.Status = "corrupt"
		out.Error = err.Error()
		return out
	}
	byName := make(map[string][]byte, len(embedded))
	for _, sk := range embedded {
		byName[sk.Name] = sk.Content
	}
	rels := make([]string, 0, len(files))
	for rel := range files {
		rels = append(rels, rel)
	}
	slices.Sort(rels)
	for _, rel := range rels {
		slashRel := filepath.ToSlash(rel)
		parts := strings.Split(slashRel, "/")
		if len(parts) < 2 || parts[len(parts)-1] != "SKILL.md" {
			continue
		}
		skillName := parts[len(parts)-2]
		want, ok := byName[skillName]
		if !ok {
			continue
		}
		full, safe := receiptPathWithinRoot(root, rel)
		if !safe {
			out.Drifted = append(out.Drifted, slashRel)
			continue
		}
		onDisk, err := os.ReadFile(full)
		if err != nil {
			if os.IsNotExist(err) {
				out.Missing = append(out.Missing, slashRel)
			} else {
				out.Drifted = append(out.Drifted, slashRel)
			}
			continue
		}
		if !bytes.Equal(onDisk, want) {
			out.Drifted = append(out.Drifted, slashRel)
		}
	}
	if len(out.Missing) > 0 || len(out.Drifted) > 0 {
		out.Status = "drift"
	} else {
		out.Status = "ok"
	}
	return out
}

func receiptPathWithinRoot(root, rel string) (string, bool) {
	if rel == "" || filepath.IsAbs(rel) || filepath.VolumeName(rel) != "" {
		return "", false
	}
	normalized := strings.ReplaceAll(rel, "\\", "/")
	if strings.HasPrefix(normalized, "/") {
		return "", false
	}
	for _, seg := range strings.Split(normalized, "/") {
		if seg == ".." {
			return "", false
		}
	}
	cleanRoot := filepath.Clean(root)
	full := filepath.Join(cleanRoot, filepath.FromSlash(normalized))
	relCheck, err := filepath.Rel(cleanRoot, full)
	if err != nil || relCheck == ".." || strings.HasPrefix(relCheck, ".."+string(filepath.Separator)) || filepath.IsAbs(relCheck) {
		return "", false
	}
	return full, true
}

func inspectAgentsDrift(root string) *assetDriftReport {
	receiptPath := filepath.Join(root, ".devcouncil-agents.json")
	out := &assetDriftReport{Status: "not_installed", Receipt: receiptPath}
	// The receipt only has to be one the installer accepts: agents and rules
	// have a fixed layout, so every embedded file is compared whether or not
	// the receipt lists it (a file added by an upgrade is drift too).
	if _, ok := readAssetReceipt(out); !ok {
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

// inspectLocalStore inspects the local workbench store and session telemetry
// without spawning `devmap`.
func inspectLocalStore(ctx context.Context, root string, allowAbsentDefaultStore bool) doctorReport {
	snap := gatescfg.Resolve(root)
	report := doctorReport{
		Root: root, WorkbenchDB: gatescfg.DefaultWorkbenchDB(root), DBOrigin: gatescfg.OriginDefault,
		ConfigPath: snap.ConfigPath, GateMode: snap.VerificationMode,
	}
	if w := devmapSessionTelemetryWarning(root); w != "" {
		report.Warnings = append(report.Warnings, w)
	}
	inspectWorkbenchStore(ctx, root, snap, allowAbsentDefaultStore, &report)
	report.OK = len(report.Problems) == 0
	return report
}

// inspectStore asks the store the questions next_task depends on, and inspects
// the workspace devmap store when present. Every question that cannot be
// answered is a problem, never a zero. When allowAbsentDefaultStore is true
// (under --mcp), a missing default store path is noted without failing the
// run; an explicit workbench.db that is missing or unreadable still fails.
func inspectStore(root string, allowAbsentDefaultStore bool) doctorReport {
	ctx := console.Context()
	report := inspectLocalStore(ctx, root, allowAbsentDefaultStore)
	inspectDevmapStore(ctx, root, &report)
	report.OK = len(report.Problems) == 0
	return report
}

func inspectWorkbenchStore(ctx context.Context, root string, snap gatescfg.Snapshot, allowAbsentDefaultStore bool, report *doctorReport) {
	if snap.Error != "" {
		report.Problems = append(report.Problems, "gate config: "+snap.Error)
	}
	selfBin, _ := os.Executable()
	if codexProblems := integrate.CheckCodexRegistration(root, selfBin, ""); len(codexProblems) > 0 {
		report.Problems = append(report.Problems, codexProblems...)
	}
	loc, err := gatescfg.ResolveWorkbenchDB(root)
	report.WorkbenchDB, report.DBOrigin = loc.Path, loc.Origin
	if err != nil {
		report.Problems = append(report.Problems, "workbench.db: "+err.Error())
		return
	}
	if _, err := os.Stat(loc.Path); err != nil {
		if allowAbsentDefaultStore && loc.Origin == gatescfg.OriginDefault && errors.Is(err, os.ErrNotExist) {
			report.storeAbsent = true
			return
		}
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

// devmapStorePath returns the active DevMap SQLite store path resolved through
// dc/devmap's canonical state-directory precedence ($DEVMAP_HOME > .devmap > .devcouncil).
func devmapStorePath(root string) string {
	return devmap.StorePath(root)
}

// checkDevmapStorePath verifies whether the resolved DevMap store file (or a
// stacked worktree delta/lease store) exists on disk without creating it or
// migrating schemas. Returns true when a regular store file is present.
func checkDevmapStorePath(root string, report *doctorReport) bool {
	dbPath := devmapStorePath(root)
	info, err := os.Stat(dbPath)
	if err != nil {
		if os.IsNotExist(err) {
			if stackedPath, ok := devmap.ResolveExistingStorePath(root); ok {
				report.DevmapDB = stackedPath
				return true
			}
			return false
		}
		report.DevmapDB = dbPath
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store %s: %v", dbPath, err))
		return false
	}
	if info.IsDir() {
		report.DevmapDB = dbPath
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store %s is a directory, not a file", dbPath))
		return false
	}
	report.DevmapDB = dbPath
	return true
}

func applyDevmapStoreFindings(env *devmapDoctorEnvelope, report *doctorReport) {
	if env == nil {
		return
	}
	storeIndexWarning := trimPtr(env.StoreIndexWarning)
	if storeIndexWarning == "" && env.hasDiagnostics {
		for _, d := range env.Diagnostics {
			if d.Code == "store_index" && strings.TrimSpace(d.Message) != "" {
				storeIndexWarning = strings.TrimSpace(d.Message)
				break
			}
		}
	}
	hasMissingDeclaredIndexes := storeIndexWarning != "" || len(env.MissingIndexes) > 0
	if hasMissingDeclaredIndexes {
		if storeIndexWarning == "" {
			storeIndexWarning = fmt.Sprintf(
				"missing declared store index(es): %s; rebuild with `devmap build`",
				strings.Join(env.MissingIndexes, ", "),
			)
		}
		report.Problems = append(report.Problems, "devmap store index: "+storeIndexWarning)
	}

	damaged := env.SearchIndexDamaged != nil && *env.SearchIndexDamaged
	if damaged {
		report.DevmapSearchIndexDamaged = true
	}
	searchWarning := trimPtr(env.SearchIndexWarning)
	if searchWarning == "" && env.hasDiagnostics {
		for _, d := range env.Diagnostics {
			if d.Code == "search_index" && strings.TrimSpace(d.Message) != "" {
				searchWarning = strings.TrimSpace(d.Message)
				break
			}
		}
	}
	// Guard against older devmap binaries that copied missing declared index
	// errors into search_index_warning: report those only under store index.
	if hasMissingDeclaredIndexes && !damaged {
		return
	}
	if damaged || searchWarning != "" {
		if searchWarning == "" {
			searchWarning = "the full-text index (`nodes_fts`) is damaged; rebuild it with `devmap repair --fts`"
		}
		report.Problems = append(report.Problems, "devmap search index: "+searchWarning)
	}
}

// inspectDevmapStore runs a strictly read-only `devmap doctor` probe when a
// workspace devmap store exists under repomap.StateDir(root).
// It never creates a store or migrates schemas.
func inspectDevmapStore(parent context.Context, root string, report *doctorReport) {
	if !checkDevmapStorePath(root, report) {
		return
	}
	env, err := runDevmapDoctor(parent, root, devmapStoreDoctorBudget)
	if err != nil {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store (%s): %v", report.DevmapDB, err))
		return
	}
	applyDevmapStoreFindings(env, report)
}

func printDoctor(r doctorReport) {
	if r.storeAbsent {
		console.Printf("task store:   %s (%s, not present)\n", r.WorkbenchDB, r.DBOrigin)
	} else {
		console.Printf("task store:   %s (%s)\n", r.WorkbenchDB, r.DBOrigin)
	}
	if r.DevmapDB != "" {
		console.Printf("devmap store: %s\n", r.DevmapDB)
	}
	console.Printf("gate mode:    %s\n", r.GateMode)
	if !r.storeAbsent && (r.ReadyItems > 0 || r.OK) {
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
	for _, w := range r.HostWarnings {
		console.Printf("host warning: %s\n", sanitizeTerminalText(w))
	}
	for _, w := range r.Warnings {
		console.Printf("warning:      %s\n", sanitizeTerminalText(w))
	}
	for _, p := range r.Problems {
		console.Printf("problem:      %s\n", sanitizeTerminalText(p))
	}
}

// sanitizeTerminalText replaces ASCII/C1 control characters (including ESC and
// line breaks) so untrusted paths echoed in diagnostics cannot inject terminal
// escape sequences or spoof output lines in text mode.
func sanitizeTerminalText(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for _, r := range s {
		switch {
		case r == '\n' || r == '\r' || r == '\t':
			b.WriteByte(' ')
		case r < 0x20 || r == 0x7f || (r >= 0x80 && r <= 0x9f):
			fmt.Fprintf(&b, "\\x%02x", r)
		default:
			b.WriteRune(r)
		}
	}
	return b.String()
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
