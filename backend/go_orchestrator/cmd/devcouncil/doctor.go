package main

import (
	"bytes"
	"context"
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
  devcouncil doctor [--json] [--mcp] [--project-root DIR] [--prefix DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, and how many
ready items it holds: all of them, and how many next_task would offer under the
gate mode in force (a task with a blocking gap is not offered under enforce).
Also delegates read-only host configuration checks to "devmap --root DIR doctor
--json" under a timeout and surfaces missing-binary, skew, host command defect,
duplicate MCP registration and duplicate Claude project skill warnings; the
two duplicate warnings also fail doctor (remedy: "devcouncil integrate claude
--apply --retire-duplicates"). Also validates $PREFIX/share/devcouncil/
install-manifest.json and inspects component receipts (components.json), PATH
shadowing across canonical names and aliases, DevCouncil domain skills, and
.devcouncil-agents.json drift without mutating any files or databases. Exits 1
when the store cannot be read, manifest drift is detected, or host checks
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
	ManifestPath             string   `json:"manifest_path,omitempty"`
	ManifestStatus           string   `json:"manifest_status,omitempty"`
	ManifestDiffs            []string `json:"manifest_diffs,omitempty"`
	Problems                 []string `json:"problems,omitempty"`
	// HostConfig and HostWarnings carry host-configuration diagnostics
	// delegated to `devmap --root <root> doctor --json`.
	HostConfig   *hostConfigReport `json:"host_config,omitempty"`
	HostWarnings []string          `json:"host_warnings,omitempty"`
	Warnings     []string          `json:"warnings,omitempty"`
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
	report := inspectStore(root, probeMCP)
	inspectManifest(&report, prefix, root)
	hostCfg, hostWarnings, hostErr := inspectHostConfig(console.Context(), root, devmapDoctorBudget)
	if hostErr != nil {
		report.Problems = append(report.Problems, "host config: "+hostErr.Error())
		report.OK = false
	} else {
		report.HostConfig = hostCfg
		report.HostWarnings = hostWarnings
		// Duplicate Claude MCP registrations and duplicate project skill copies
		// beside an enabled plugin fail doctor, matching `devmap integrate
		// claude --check`; `--retire-duplicates` is the remedy devmap names.
		if hostCfg.DuplicateMCPRegistrationWarning != "" {
			report.Problems = append(report.Problems, "duplicate mcp: "+hostCfg.DuplicateMCPRegistrationWarning)
			report.OK = false
		}
		if hostCfg.DuplicateSkillsWarning != "" {
			report.Problems = append(report.Problems, "duplicate skills: "+hostCfg.DuplicateSkillsWarning)
			report.OK = false
		}
	}
	attachInstallDiagnostics(&report, root, prefix, os.Getenv("PATH"))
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

// inspectHostConfig runs the resolved `devmap` binary in read-only mode
// (`devmap --root <root> doctor --json`) under a bounded timeout and extracts
// host configuration warnings without duplicating config parsers in Go.
func inspectHostConfig(parent context.Context, root string, budget time.Duration) (*hostConfigReport, []string, error) {
	bin, err := resolveDevmap(root)
	if err != nil {
		return nil, nil, err
	}
	ctx, cancel := context.WithTimeout(parent, budget)
	defer cancel()
	// bin is resolved by resolveDevmap (proc.ResolveComponent), which refuses
	// repository-local binaries and invokes devmap directly without a shell.
	// nosemgrep: go.lang.security.audit.dangerous-exec-command
	cmd := exec.CommandContext(ctx, bin, "--root", root, "doctor", "--json")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = 2 * time.Second
	stdout := &proc.CappedBuffer{Limit: devmapDoctorMaxStdout}
	stderr := &tailBuffer{max: 2048}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return nil, nil, fmt.Errorf("devmap doctor timed out after %s", budget)
	}
	if runErr != nil {
		tail := strings.TrimSpace(stderr.String())
		if tail != "" {
			return nil, nil, fmt.Errorf("devmap doctor failed: %v (%s)", runErr, tail)
		}
		return nil, nil, fmt.Errorf("devmap doctor failed: %v", runErr)
	}
	if stdout.Overflowed() {
		return nil, nil, fmt.Errorf("devmap doctor output exceeded %d bytes", devmapDoctorMaxStdout)
	}
	var payload *struct {
		MissingBinaryWarning            *string `json:"missing_binary_warning"`
		BinarySkewWarning               *string `json:"binary_skew_warning"`
		HostCommandDefectWarning        *string `json:"host_command_defect_warning"`
		DuplicateMCPRegistrationWarning *string `json:"duplicate_mcp_registration_warning"`
		DuplicateSkillsWarning          *string `json:"duplicate_skills_warning"`
	}
	if err := json.Unmarshal(stdout.Bytes(), &payload); err != nil {
		return nil, nil, fmt.Errorf("devmap doctor returned invalid JSON: %w", err)
	}
	if payload == nil {
		return nil, nil, fmt.Errorf("devmap doctor returned invalid JSON: expected object, got null")
	}
	cfg := &hostConfigReport{}
	var warnings []string
	if payload.MissingBinaryWarning != nil && *payload.MissingBinaryWarning != "" {
		cfg.MissingBinaryWarning = *payload.MissingBinaryWarning
		warnings = append(warnings, "missing binary: "+cfg.MissingBinaryWarning)
	}
	if payload.BinarySkewWarning != nil && *payload.BinarySkewWarning != "" {
		cfg.BinarySkewWarning = *payload.BinarySkewWarning
		warnings = append(warnings, "binary skew: "+cfg.BinarySkewWarning)
	}
	if payload.HostCommandDefectWarning != nil && *payload.HostCommandDefectWarning != "" {
		cfg.HostCommandDefectWarning = *payload.HostCommandDefectWarning
		warnings = append(warnings, "host command defect: "+cfg.HostCommandDefectWarning)
	}
	if payload.DuplicateMCPRegistrationWarning != nil && *payload.DuplicateMCPRegistrationWarning != "" {
		cfg.DuplicateMCPRegistrationWarning = *payload.DuplicateMCPRegistrationWarning
		warnings = append(warnings, "duplicate MCP registration: "+cfg.DuplicateMCPRegistrationWarning)
	}
	if payload.DuplicateSkillsWarning != nil && *payload.DuplicateSkillsWarning != "" {
		cfg.DuplicateSkillsWarning = *payload.DuplicateSkillsWarning
		warnings = append(warnings, "duplicate skills: "+cfg.DuplicateSkillsWarning)
	}
	return cfg, warnings, nil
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
	destSet := map[string]bool{}
	for rel := range files {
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

// inspectStore asks the store the questions next_task depends on, and inspects
// the workspace devmap store when present. Every question that cannot be
// answered is a problem, never a zero. When allowAbsentDefaultStore is true
// (under --mcp), a missing default store path is noted without failing the
// run; an explicit workbench.db that is missing or unreadable still fails.
func inspectStore(root string, allowAbsentDefaultStore bool) doctorReport {
	snap := gatescfg.Resolve(root)
	report := doctorReport{
		Root: root, WorkbenchDB: gatescfg.DefaultWorkbenchDB(root), DBOrigin: gatescfg.OriginDefault,
		ConfigPath: snap.ConfigPath, GateMode: snap.VerificationMode,
	}
	if w := devmapSessionTelemetryWarning(root); w != "" {
		report.Warnings = append(report.Warnings, w)
	}
	ctx := console.Context()
	inspectWorkbenchStore(ctx, root, snap, allowAbsentDefaultStore, &report)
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
	ctx, cancel := context.WithTimeout(parent, devmapStoreDoctorBudget)
	defer cancel()
	cmd := exec.CommandContext(ctx, bin, "--json", "--root", root, "--db", dbPath, "doctor")
	proc.ConfigureGroup(cmd)
	cmd.Env = append(os.Environ(), "DEVMAP_AUTOSPAWN=0")
	cmd.WaitDelay = 2 * time.Second
	stdout := &proc.CappedBuffer{Limit: devmapDoctorMaxStdout}
	stderr := &tailBuffer{max: 2048}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store (%s): devmap doctor timed out after %s", dbPath, devmapStoreDoctorBudget))
		return
	}
	if runErr != nil {
		detail := strings.TrimSpace(stderr.String())
		if detail == "" {
			detail = runErr.Error()
		}
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store (%s): %s", dbPath, detail))
		return
	}
	if stdout.Overflowed() {
		report.Problems = append(report.Problems, fmt.Sprintf("devmap store (%s): devmap doctor output exceeded %d bytes", dbPath, devmapDoctorMaxStdout))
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
	if r.ManifestStatus != "" {
		console.Printf("manifest:     %s (%s)\n", sanitizeTerminalText(r.ManifestStatus), sanitizeTerminalText(r.ManifestPath))
		for _, d := range r.ManifestDiffs {
			console.Printf("manifest diff: %s\n", sanitizeTerminalText(d))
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
