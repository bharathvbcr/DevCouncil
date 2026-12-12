package main

import (
	"bufio"
	"context"
	"encoding/json/jsontext"
	json "encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// mcpProbeBudget bounds one server's whole probe: start, initialize and
// tools/list. The host builds its write gate before it reads stdin, so a slow
// handshake is a finding to time, not a hang to wait out.
const mcpProbeBudget = 30 * time.Second

// hostInventoryBudget bounds querying `devmap doctor --json` for host-configured
// MCP binary paths.
const hostInventoryBudget = 15 * time.Second

// mcpProbeMaxLine bounds one reply line. DevMap's tools/list is about 80 KiB.
const mcpProbeMaxLine = 8 * 1024 * 1024

// mcpProbeProtocol is a handshake revision both servers accept.
const mcpProbeProtocol = "2025-06-18"

// mcpProbe is what `doctor --mcp` says about one MCP server.
type mcpProbe struct {
	Server  string   `json:"server"`
	Source  string   `json:"source,omitempty"`
	Command []string `json:"command"`
	// Status is ok, failed (it ran and something was wrong) or not_run (it
	// could not be started). not_run is never reported as ok.
	Status       string   `json:"status"`
	Reason       string   `json:"reason,omitempty"`
	BuildID      string   `json:"build_id,omitempty"`
	StartMS      int64    `json:"start_ms"`
	InitializeMS int64    `json:"initialize_ms"`
	ToolsListMS  int64    `json:"tools_list_ms"`
	Tools        int      `json:"tools"`
	MissingTools []string `json:"missing_tools,omitempty"`
	ExtraTools   []string `json:"extra_tools,omitempty"`
	Stderr       string   `json:"stderr_tail,omitempty"`
}

// mcpServerSpec is one server to probe. want, when set, is the tool list it
// must advertise exactly. wantBuildID, when set (and not "unknown"), is the
// serverInfo.buildId it must report.
type mcpServerSpec struct {
	name        string
	source      string
	bin         string
	args        []string
	env         []string
	want        []string
	wantBuildID string
	// notRun is set when the server could not even be located.
	notRun string
}

type hostInventoryEntry struct {
	Path   string `json:"path"`
	Source string `json:"source"`
	Exists *bool  `json:"exists,omitempty"`
}

type devmapDoctorInventory struct {
	Build struct {
		ID string `json:"id"`
	} `json:"build"`
	HostMCPBinaries struct {
		Devmap     []hostInventoryEntry `json:"devmap"`
		Devcouncil []hostInventoryEntry `json:"devcouncil"`
	} `json:"host_mcp_binaries"`
	Binaries []hostInventoryEntry `json:"binaries"`
}

// queryHostMCPInventory runs `<devmap> doctor --json` to read host-configured
// MCP binary paths from devmap's host inventory without duplicating host
// config parsing in Go.
func queryHostMCPInventory(ctx context.Context, devmapBin, root string) (*devmapDoctorInventory, error) {
	qctx, cancel := context.WithTimeout(ctx, hostInventoryBudget)
	defer cancel()
	cmd := exec.CommandContext(qctx, devmapBin, "--root", root, "doctor", "--json")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = 2 * time.Second
	stdout := &proc.CappedBuffer{Limit: devmapDoctorMaxStdout}
	cmd.Stdout = stdout
	runErr, timedOut := proc.RunBounded(qctx, cmd.Run)
	if timedOut || errors.Is(qctx.Err(), context.DeadlineExceeded) {
		return nil, fmt.Errorf("devmap doctor timed out after %s", hostInventoryBudget)
	}
	if runErr != nil {
		return nil, runErr
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("devmap doctor output exceeded %d bytes", devmapDoctorMaxStdout)
	}
	var inv devmapDoctorInventory
	if err := json.Unmarshal(stdout.Bytes(), &inv); err != nil {
		return nil, err
	}
	return &inv, nil
}

// buildMCPServerSpecs constructs the unique server specs to probe from devmap's
// host inventory, falling back to selfBin (os.Executable()) and devmapBin
// (resolveDevmap(root)) when no host config exists for a server.
func buildMCPServerSpecs(root, selfBin string, selfErr error, devmapBin string, devmapErr error, inv *devmapDoctorInventory) []mcpServerSpec {
	wantDevcouncilBuild := version.BuildID()
	if wantDevcouncilBuild == "unknown" {
		wantDevcouncilBuild = ""
	}
	wantDevmapBuild := ""
	if inv != nil && inv.Build.ID != "" && inv.Build.ID != "unknown" {
		wantDevmapBuild = inv.Build.ID
	}

	var devcouncilEntries []hostInventoryEntry
	var devmapEntries []hostInventoryEntry
	if inv != nil {
		devcouncilEntries = inv.HostMCPBinaries.Devcouncil
		devmapEntries = inv.HostMCPBinaries.Devmap
		if len(devmapEntries) == 0 {
			for _, b := range inv.Binaries {
				if b.Path == "" || b.Source == "PATH" || b.Source == "current_exe" {
					continue
				}
				devmapEntries = append(devmapEntries, b)
			}
		}
	}

	var specs []mcpServerSpec

	// 1. Host-configured devcouncil MCP paths (or fallback to os.Executable()).
	seenDevcouncil := make(map[string]bool)
	for _, entry := range devcouncilEntries {
		p := strings.TrimSpace(entry.Path)
		if p == "" || seenDevcouncil[p] {
			continue
		}
		seenDevcouncil[p] = true
		spec := mcpServerSpec{
			name:        "devcouncil",
			source:      entry.Source,
			bin:         p,
			args:        []string{"mcp"},
			env:         []string{"DEVCOUNCIL_PROJECT_ROOT=" + root},
			want:        devcouncil.ServedToolNames(),
			wantBuildID: wantDevcouncilBuild,
		}
		if entry.Exists != nil && !*entry.Exists {
			spec.notRun = fmt.Sprintf("host-configured devcouncil binary is missing: %s (%s)", p, entry.Source)
		} else if _, err := os.Stat(p); err != nil {
			spec.notRun = fmt.Sprintf("host-configured devcouncil binary is missing: %s (%v)", p, err)
		}
		specs = append(specs, spec)
	}
	if len(seenDevcouncil) == 0 {
		host := mcpServerSpec{
			name:        "devcouncil",
			args:        []string{"mcp"},
			env:         []string{"DEVCOUNCIL_PROJECT_ROOT=" + root},
			want:        devcouncil.ServedToolNames(),
			wantBuildID: wantDevcouncilBuild,
		}
		if selfErr != nil {
			host.notRun = "this executable's path is unknown: " + selfErr.Error()
		} else {
			host.bin = selfBin
		}
		specs = append(specs, host)
	}

	// 2. Host-configured devmap MCP paths (or fallback to resolveDevmap(root)).
	seenDevmap := make(map[string]bool)
	for _, entry := range devmapEntries {
		p := strings.TrimSpace(entry.Path)
		if p == "" || seenDevmap[p] {
			continue
		}
		seenDevmap[p] = true
		spec := mcpServerSpec{
			name:        "devmap",
			source:      entry.Source,
			bin:         p,
			args:        []string{"mcp", "--root", root},
			wantBuildID: wantDevmapBuild,
		}
		if entry.Exists != nil && !*entry.Exists {
			spec.notRun = fmt.Sprintf("host-configured devmap binary is missing: %s (%s)", p, entry.Source)
		} else if _, err := os.Stat(p); err != nil {
			spec.notRun = fmt.Sprintf("host-configured devmap binary is missing: %s (%v)", p, err)
		}
		specs = append(specs, spec)
	}
	if len(seenDevmap) == 0 {
		devmapSpec := mcpServerSpec{
			name:        "devmap",
			args:        []string{"mcp", "--root", root},
			wantBuildID: wantDevmapBuild,
		}
		if devmapErr != nil {
			devmapSpec.notRun = devmapErr.Error()
		} else {
			devmapSpec.bin = devmapBin
		}
		specs = append(specs, devmapSpec)
	}

	return specs
}

// mcpServers discovers host-configured MCP binary paths from devmap's host
// inventory, falling back to os.Executable() and resolveDevmap(root) when no
// host config exists.
func mcpServers(ctx context.Context, root string) []mcpServerSpec {
	selfBin, selfErr := os.Executable()
	devmapBin, devmapErr := resolveDevmap(root)
	var inv *devmapDoctorInventory
	if devmapErr == nil && devmapBin != "" {
		if parsed, err := queryHostMCPInventory(ctx, devmapBin, root); err == nil {
			inv = parsed
		}
	}
	return buildMCPServerSpecs(root, selfBin, selfErr, devmapBin, devmapErr, inv)
}

func probeMCPServers(ctx context.Context, root string) []mcpProbe {
	specs := mcpServers(ctx, root)
	out := make([]mcpProbe, 0, len(specs))
	for _, spec := range specs {
		out = append(out, probeMCPServer(ctx, spec, mcpProbeBudget))
	}
	// Detect cross-path build-ID skew when multiple host-configured paths for
	// the same server report different build IDs.
	firstBuild := make(map[string]string)
	for i := range out {
		if out[i].Status != "ok" || out[i].BuildID == "" || out[i].BuildID == "unknown" {
			continue
		}
		if prev, ok := firstBuild[out[i].Server]; !ok {
			firstBuild[out[i].Server] = out[i].BuildID
		} else if prev != out[i].BuildID {
			out[i].Status = "failed"
			out[i].Reason = fmt.Sprintf(
				"build-ID skew across configured %s paths: got %q, another configured path reported %q",
				out[i].Server, out[i].BuildID, prev,
			)
		}
	}
	return out
}

// probeMCPServer starts one server, runs initialize and tools/list, and stops
// it. The child is killed by the process handle this function started, under
// budget, and never by name.
func probeMCPServer(parent context.Context, spec mcpServerSpec, budget time.Duration) (report mcpProbe) {
	report = mcpProbe{
		Server:  spec.name,
		Source:  spec.source,
		Command: append([]string{spec.bin}, spec.args...),
		Status:  "not_run",
	}
	if spec.notRun != "" {
		report.Reason = spec.notRun
		return report
	}
	ctx, cancel := context.WithTimeout(parent, budget)
	defer cancel()
	cmd := exec.CommandContext(ctx, spec.bin, spec.args...)
	proc.ConfigureGroup(cmd)
	cmd.Env = append(os.Environ(), spec.env...)
	cmd.WaitDelay = 2 * time.Second
	stderr := &tailBuffer{max: 2048}
	cmd.Stderr = stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		report.Reason = err.Error()
		return report
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		report.Reason = err.Error()
		return report
	}
	started := time.Now()
	if err := cmd.Start(); err != nil {
		report.Reason = "start: " + err.Error()
		return report
	}
	report.StartMS = time.Since(started).Milliseconds()
	defer func() {
		_ = stdin.Close()
		cancel()
		_ = cmd.Wait()
		report.Stderr = strings.TrimSpace(stderr.String())
	}()
	report.Status = "failed"
	lines := bufio.NewReaderSize(stdout, 64*1024)

	phase := time.Now()
	if err := sendFrame(stdin, map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": map[string]any{
		"protocolVersion": mcpProbeProtocol, "capabilities": map[string]any{},
		"clientInfo": map[string]any{"name": "devcouncil-doctor", "version": Version},
	}}); err != nil {
		report.Reason = "initialize: " + err.Error()
		return report
	}
	initResult, err := readReply(ctx, lines, 1, budget)
	if err != nil {
		report.Reason = "initialize: " + err.Error()
		return report
	}
	report.InitializeMS = time.Since(phase).Milliseconds()
	var initPayload struct {
		ServerInfo struct {
			Name    string `json:"name"`
			Version string `json:"version"`
			BuildID string `json:"buildId"`
		} `json:"serverInfo"`
	}
	if json.Unmarshal(initResult, &initPayload) == nil {
		report.BuildID = strings.TrimSpace(initPayload.ServerInfo.BuildID)
	}
	if spec.wantBuildID != "" && report.BuildID != "" && report.BuildID != "unknown" && report.BuildID != spec.wantBuildID {
		report.Reason = fmt.Sprintf(
			"build-ID skew: server reported buildId %q, expected %q; reinstall or re-run integrate",
			report.BuildID, spec.wantBuildID,
		)
		return report
	}

	phase = time.Now()
	if err := sendFrame(stdin, map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"}); err != nil {
		report.Reason = "initialized: " + err.Error()
		return report
	}
	if err := sendFrame(stdin, map[string]any{"jsonrpc": "2.0", "id": 2, "method": "tools/list"}); err != nil {
		report.Reason = "tools/list: " + err.Error()
		return report
	}
	result, err := readReply(ctx, lines, 2, budget)
	if err != nil {
		report.Reason = "tools/list: " + err.Error()
		return report
	}
	report.ToolsListMS = time.Since(phase).Milliseconds()
	var listed struct {
		Tools []struct {
			Name string `json:"name"`
		} `json:"tools"`
	}
	if err := json.Unmarshal(result, &listed); err != nil {
		report.Reason = "tools/list result: " + err.Error()
		return report
	}
	report.Tools = len(listed.Tools)
	if report.Tools == 0 {
		report.Reason = "tools/list returned no tools"
		return report
	}
	if spec.want != nil {
		got := make([]string, 0, len(listed.Tools))
		for _, t := range listed.Tools {
			got = append(got, t.Name)
		}
		report.MissingTools, report.ExtraTools = setDifference(spec.want, got), setDifference(got, spec.want)
		if len(report.MissingTools) > 0 || len(report.ExtraTools) > 0 {
			report.Reason = "the served tools differ from this binary's list; the server on this path is another build"
			return report
		}
	}
	report.Status = "ok"
	return report
}

// sendFrame writes one JSON-RPC frame as a line. encoding/json/v2 writes a
// map's members in iteration order unless asked not to, so without
// Deterministic the same frame reached a server with its members in a
// different order from one probe to the next. A server is entitled to read
// members in any order, but the bytes a probe sends should not change between
// runs: a diagnostic that reports "no answer" because of how its own request
// was spelled is reporting on itself.
func sendFrame(w io.Writer, frame map[string]any) error {
	data, err := json.Marshal(frame, json.Deterministic(true))
	if err != nil {
		return err
	}
	_, err = w.Write(append(data, '\n'))
	return err
}

// readReply reads lines until the response with the given id, skipping
// notifications. A JSON-RPC error is returned as an error.
func readReply(ctx context.Context, r *bufio.Reader, id int, budget time.Duration) (jsontext.Value, error) {
	for {
		line, err := readBoundedLine(r, mcpProbeMaxLine)
		if err != nil {
			if ctxErr := ctx.Err(); ctxErr != nil {
				return nil, fmt.Errorf("no answer within %s", budget)
			}
			return nil, err
		}
		var msg struct {
			ID     jsontext.Value `json:"id"`
			Result jsontext.Value `json:"result"`
			Error  *struct {
				Code    int    `json:"code"`
				Message string `json:"message"`
			} `json:"error"`
		}
		if json.Unmarshal(line, &msg) != nil || string(msg.ID) != fmt.Sprint(id) {
			continue
		}
		if msg.Error != nil {
			return nil, fmt.Errorf("error %d: %s", msg.Error.Code, msg.Error.Message)
		}
		return msg.Result, nil
	}
}

func readBoundedLine(r *bufio.Reader, limit int) ([]byte, error) {
	var buf []byte
	for {
		chunk, err := r.ReadSlice('\n')
		buf = append(buf, chunk...)
		if len(buf) > limit {
			return nil, fmt.Errorf("a reply line passed %d bytes", limit)
		}
		if err == nil {
			return buf, nil
		}
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if errors.Is(err, io.EOF) {
			return nil, errors.New("the server closed its output before answering")
		}
		return nil, err
	}
}

func setDifference(a, b []string) []string {
	in := make(map[string]bool, len(b))
	for _, s := range b {
		in[s] = true
	}
	var out []string
	for _, s := range a {
		if !in[s] {
			out = append(out, s)
		}
	}
	sort.Strings(out)
	return out
}

// tailBuffer keeps the last max bytes written to it.
type tailBuffer struct {
	max  int
	data []byte
}

func (t *tailBuffer) Write(p []byte) (int, error) {
	t.data = append(t.data, p...)
	if over := len(t.data) - t.max; over > 0 {
		t.data = t.data[over:]
	}
	return len(p), nil
}

func (t *tailBuffer) String() string { return string(t.data) }
