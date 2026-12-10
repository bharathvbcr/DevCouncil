package main

import (
	"context"
	json "encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

// devmapDoctorBudget bounds the read-only `devmap --root <root> doctor --json`
// subprocess that supplies host configuration diagnostics.
const devmapDoctorBudget = 20 * time.Second

// devmapDoctorMaxStdout caps the JSON output buffered from `devmap doctor --json`
// so a misbehaving subprocess cannot exhaust memory before the timeout fires.
const devmapDoctorMaxStdout = 1 << 20 // 1 MiB

const doctorHelp = `devcouncil doctor — which store next_task reads, and what it holds

Usage:
  devcouncil doctor [--json] [--mcp] [--project-root DIR]

Reports the task store (the workbench.db config key, default
.devcouncil/state.sqlite), whether it can be opened, the gate mode, and how many
ready items it holds: all of them, and how many next_task would offer under the
gate mode in force (a task with a blocking gap is not offered under enforce).
Also delegates read-only host configuration checks to "devmap --root DIR doctor
--json" under a timeout and surfaces missing-binary, skew, host command defect,
and duplicate MCP registration warnings. Exits 1 when the store cannot be read
or host checks cannot run (under --mcp, an absent default task store is noted
without failing when all MCP probes pass; an explicit workbench.db that is
missing or unreadable still exits 1).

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
	// HostConfig and HostWarnings carry host-configuration diagnostics
	// delegated to `devmap --root <root> doctor --json`.
	HostConfig   *hostConfigReport `json:"host_config,omitempty"`
	HostWarnings []string          `json:"host_warnings,omitempty"`
	Warnings     []string          `json:"warnings,omitempty"`
	// MCP is present only under --mcp.
	MCP []mcpProbe `json:"mcp,omitempty"`
	// storeAbsent is true when --mcp tolerated an absent default task store.
	storeAbsent bool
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
	report := inspectStore(root, probeMCP)
	hostCfg, hostWarnings, hostErr := inspectHostConfig(console.Context(), root, devmapDoctorBudget)
	if hostErr != nil {
		report.Problems = append(report.Problems, "host config: "+hostErr.Error())
		report.OK = false
	} else {
		report.HostConfig = hostCfg
		report.HostWarnings = hostWarnings
	}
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
	return cfg, warnings, nil
}

// inspectStore asks the store the questions next_task depends on. Every
// question that cannot be answered is a problem, never a zero. When
// allowAbsentDefaultStore is true (under --mcp), a missing default store path
// is noted without failing the run; an explicit workbench.db that is missing or
// unreadable still fails.
func inspectStore(root string, allowAbsentDefaultStore bool) doctorReport {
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
	selfBin, _ := os.Executable()
	if codexProblems := integrate.CheckCodexRegistration(root, selfBin, ""); len(codexProblems) > 0 {
		report.Problems = append(report.Problems, codexProblems...)
	}
	loc, err := gatescfg.ResolveWorkbenchDB(root)
	report.WorkbenchDB, report.DBOrigin = loc.Path, loc.Origin
	if err != nil {
		report.Problems = append(report.Problems, "workbench.db: "+err.Error())
		return report
	}
	if _, err := os.Stat(loc.Path); err != nil {
		if allowAbsentDefaultStore && loc.Origin == gatescfg.OriginDefault && errors.Is(err, os.ErrNotExist) {
			report.storeAbsent = true
			report.OK = len(report.Problems) == 0
			return report
		}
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
	if r.storeAbsent {
		console.Printf("task store:   %s (%s, not present)\n", r.WorkbenchDB, r.DBOrigin)
	} else {
		console.Printf("task store:   %s (%s)\n", r.WorkbenchDB, r.DBOrigin)
	}
	console.Printf("gate mode:    %s\n", r.GateMode)
	if !r.storeAbsent && (r.ReadyItems > 0 || r.OK) {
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
