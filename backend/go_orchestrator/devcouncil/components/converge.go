package components

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// ConvergeHelpText documents `devcouncil converge`.
const ConvergeHelpText = `devcouncil converge — reconcile binaries, aliases, workspaces, host configs, and plugins against the install manifest

Usage:
  devcouncil converge [--dry-run] [--workspace DIR] [--prefix DIR] [--json]

Reconciles installed binaries and aliases under --prefix (default: $PREFIX or
~/.local), migrates legacy components.json / .devcouncil-skills.json /
.devcouncil-agents.json receipts, and refreshes stale host MCP configs, skills,
agents, and sibling Claude profiles across all registered workspaces.

Options:
  --dry-run        report planned changes without mutating any files or the manifest
  --workspace DIR  register and reconcile DIR (repeatable; defaults to all registered workspaces)
  --prefix DIR     install prefix holding share/devcouncil/install-manifest.json
  --json           emit machine-readable JSON report
  -h, --help       this help
`

// ConvergeOptions configures a Converge run.
type ConvergeOptions struct {
	Prefix     string
	DryRun     bool
	Workspaces []string
	HomeDir    string // defaults to os.UserHomeDir()
	DevmapBin  string // optional explicit devmap binary
	SelfBin    string // optional explicit devcouncil binary
	Runner     Runner
	// SkipProfiles skips scanning ~/.claude* sibling profiles when true.
	SkipProfiles bool
}

// ConvergeAction records one planned or applied reconciliation step.
type ConvergeAction struct {
	Kind    string `json:"kind"` // binary, alias, workspace, skills, agents, host_config, plugin, manifest
	Target  string `json:"target"`
	Status  string `json:"status"` // ok, updated, would_update, skipped, error
	Details string `json:"details,omitempty"`
}

// ConvergeReport is the structured result of `devcouncil converge`.
type ConvergeReport struct {
	OK           bool             `json:"ok"`
	DryRun       bool             `json:"dry_run"`
	Prefix       string           `json:"prefix"`
	ManifestPath string           `json:"manifest_path"`
	Changed      bool             `json:"changed"`
	Actions      []ConvergeAction `json:"actions,omitempty"`
	Errors       []string         `json:"errors,omitempty"`
}

// Converge reconciles binaries, aliases, host MCP configs, skills, agents, and
// sibling Claude profiles against $PREFIX/share/devcouncil/install-manifest.json.
// When DryRun is true, nothing on disk (including the manifest) is mutated.
func Converge(opts ConvergeOptions) (ConvergeReport, error) {
	prefix := strings.TrimSpace(opts.Prefix)
	if prefix == "" {
		prefix = DefaultPrefix()
	}
	report := ConvergeReport{
		OK:           true,
		DryRun:       opts.DryRun,
		Prefix:       prefix,
		ManifestPath: ManifestPath(prefix),
	}

	m, err := LoadManifest(prefix)
	if err != nil {
		report.OK = false
		report.Errors = append(report.Errors, err.Error())
		return report, err
	}

	manifestDirty := false
	// If install-manifest.json doesn't exist yet but legacy components.json did,
	// migrating it counts as a manifest update.
	if _, statErr := os.Stat(ManifestPath(prefix)); errors.Is(statErr, fs.ErrNotExist) && len(m.Binaries) > 0 {
		manifestDirty = true
		status := "updated"
		if opts.DryRun {
			status = "would_update"
		}
		report.Actions = append(report.Actions, ConvergeAction{
			Kind:    "manifest",
			Target:  ManifestPath(prefix),
			Status:  status,
			Details: "migrate legacy components.json into install-manifest.json",
		})
	}

	// 1. Reconcile binaries and aliases under $PREFIX/bin.
	bindir := filepath.Join(prefix, "bin")
	for _, c := range Catalog {
		binName := rustBinaryName(c.Binary)
		if c.ID == "host" {
			binName = hostBinaryName()
		}
		binPath := filepath.Join(bindir, binName)
		rec, recorded := m.Binaries[c.ID]
		if recorded && rec.Path != "" {
			binPath = rec.Path
		}
		info, statErr := os.Stat(binPath)
		if statErr != nil || info.IsDir() {
			if recorded {
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "binary",
					Target:  binPath,
					Status:  "skipped",
					Details: fmt.Sprintf("%s recorded in manifest but missing on disk", c.ID),
				})
			}
			continue
		}
		digest, derr := FileSHA256(binPath)
		if derr == nil && (!recorded || rec.SHA256 != digest || !slices.Equal(rec.Aliases, c.Aliases)) {
			status := "updated"
			if opts.DryRun {
				status = "would_update"
			} else {
				rec.Binary = c.Binary
				rec.Path = binPath
				rec.SHA256 = digest
				rec.Aliases = append([]string(nil), c.Aliases...)
				if rec.InstalledAt == "" {
					rec.InstalledAt = time.Now().UTC().Format(time.RFC3339)
				}
				m.Binaries[c.ID] = rec
			}
			manifestDirty = true
			report.Actions = append(report.Actions, ConvergeAction{
				Kind:    "binary",
				Target:  binPath,
				Status:  status,
				Details: fmt.Sprintf("recorded digest for %s", c.ID),
			})
		}
		// Reconcile aliases for installed binary.
		targetDir := filepath.Dir(binPath)
		for _, alias := range c.Aliases {
			aliasPath := filepath.Join(targetDir, alias)
			if runtime.GOOS == "windows" {
				aliasPath += ".exe"
			}
			needsAlias := aliasNeedsUpdate(aliasPath, c.Binary, binPath)
			if !needsAlias {
				continue
			}
			if opts.DryRun {
				report.Changed = true
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "alias",
					Target:  aliasPath,
					Status:  "would_update",
					Details: fmt.Sprintf("link %s -> %s", alias, c.Binary),
				})
				continue
			}
			if err := installComponentLink(targetDir, c.Binary, alias); err != nil {
				report.OK = false
				report.Errors = append(report.Errors, fmt.Sprintf("alias %s: %v", aliasPath, err))
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "alias",
					Target:  aliasPath,
					Status:  "error",
					Details: err.Error(),
				})
			} else {
				report.Changed = true
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "alias",
					Target:  aliasPath,
					Status:  "updated",
					Details: fmt.Sprintf("linked %s -> %s", alias, c.Binary),
				})
			}
		}
	}

	// 2. Collect target workspaces: explicit --workspace flags, or all registered workspaces.
	targetWorkspaces := make([]string, 0, len(opts.Workspaces)+len(m.Workspaces))
	seenWS := map[string]bool{}
	for _, ws := range opts.Workspaces {
		abs, err := filepath.Abs(ws)
		if err != nil {
			report.OK = false
			report.Errors = append(report.Errors, fmt.Sprintf("workspace %s: %v", ws, err))
			continue
		}
		if !seenWS[abs] {
			seenWS[abs] = true
			targetWorkspaces = append(targetWorkspaces, abs)
		}
	}
	if len(opts.Workspaces) == 0 {
		for ws := range m.Workspaces {
			if !seenWS[ws] {
				seenWS[ws] = true
				targetWorkspaces = append(targetWorkspaces, ws)
			}
		}
	}
	sort.Strings(targetWorkspaces)

	devmapBin := resolveConvergeDevmap(prefix, opts.DevmapBin)
	selfBin := opts.SelfBin
	if selfBin == "" {
		if rec, ok := m.Binaries["host"]; ok && rec.Path != "" {
			if _, err := os.Stat(rec.Path); err == nil {
				selfBin = rec.Path
			}
		}
	}

	// 3. Reconcile each workspace: migrate receipts, refresh skills, agents, and host MCP configs.
	for _, ws := range targetWorkspaces {
		info, err := os.Stat(ws)
		if err != nil || !info.IsDir() {
			report.Actions = append(report.Actions, ConvergeAction{
				Kind:    "workspace",
				Target:  ws,
				Status:  "skipped",
				Details: "workspace directory does not exist",
			})
			continue
		}
		migrated, err := MigrateWorkspaceReceipts(&m, ws)
		if err != nil {
			report.OK = false
			report.Errors = append(report.Errors, fmt.Sprintf("workspace %s: %v", ws, err))
			continue
		}
		if migrated {
			manifestDirty = true
			status := "updated"
			if opts.DryRun {
				status = "would_update"
			}
			report.Actions = append(report.Actions, ConvergeAction{
				Kind:    "workspace",
				Target:  ws,
				Status:  status,
				Details: "registered workspace and migrated legacy receipts",
			})
		}

		wsRec := m.Workspaces[ws]
		wsChanged := false

		// 3a. Reconcile skills when workspace has skills receipt or registered skill hashes.
		if len(wsRec.SkillsHashes) > 0 || fileExists(filepath.Join(ws, ".devcouncil-skills.json")) {
			if devmapBin == "" {
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "skills",
					Target:  ws,
					Status:  "skipped",
					Details: "devmap binary not available",
				})
			} else {
				changed, err := convergeWorkspaceSkills(ws, devmapBin, opts.DryRun)
				if err != nil {
					report.OK = false
					report.Errors = append(report.Errors, fmt.Sprintf("skills %s: %v", ws, err))
					report.Actions = append(report.Actions, ConvergeAction{
						Kind:    "skills",
						Target:  ws,
						Status:  "error",
						Details: err.Error(),
					})
				} else if changed {
					wsChanged = true
					report.Changed = true
					status := "updated"
					if opts.DryRun {
						status = "would_update"
					}
					report.Actions = append(report.Actions, ConvergeAction{
						Kind:    "skills",
						Target:  ws,
						Status:  status,
						Details: "refreshed workspace skills",
					})
				}
			}
		}

		// 3b. Reconcile Antigravity agents when workspace has .devcouncil-agents.json or registered agent hashes.
		if len(wsRec.AgentsHashes) > 0 || fileExists(filepath.Join(ws, ".devcouncil-agents.json")) {
			if devmapBin == "" {
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "agents",
					Target:  ws,
					Status:  "skipped",
					Details: "devmap binary not available",
				})
			} else {
				changed, err := convergeWorkspaceAgents(ws, devmapBin, opts.DryRun)
				if err != nil {
					report.OK = false
					report.Errors = append(report.Errors, fmt.Sprintf("agents %s: %v", ws, err))
					report.Actions = append(report.Actions, ConvergeAction{
						Kind:    "agents",
						Target:  ws,
						Status:  "error",
						Details: err.Error(),
					})
				} else if changed {
					wsChanged = true
					report.Changed = true
					status := "updated"
					if opts.DryRun {
						status = "would_update"
					}
					report.Actions = append(report.Actions, ConvergeAction{
						Kind:    "agents",
						Target:  ws,
						Status:  status,
						Details: "refreshed workspace agents",
					})
				}
			}
		}

		// 3c. Reconcile host MCP configs for each host registered on this workspace.
		for _, host := range wsRec.Hosts {
			if devmapBin == "" {
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "host_config",
					Target:  fmt.Sprintf("%s:%s", host, ws),
					Status:  "skipped",
					Details: "devmap binary not available",
				})
				continue
			}
			mode := integrate.ModeApply
			if opts.DryRun {
				mode = integrate.ModeCheck
			}
			rec, err := integrate.Run(integrate.Options{
				Root:          ws,
				Host:          host,
				Mode:          mode,
				DevmapBin:     devmapBin,
				SelfBin:       selfBin,
				DevmapCommand: devmapBin,
			})
			if err != nil {
				report.OK = false
				report.Errors = append(report.Errors, fmt.Sprintf("host %s in %s: %v", host, ws, err))
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "host_config",
					Target:  fmt.Sprintf("%s:%s", host, ws),
					Status:  "error",
					Details: err.Error(),
				})
				continue
			}
			drifted := rec.Drifted()
			if len(drifted) > 0 {
				wsChanged = true
				report.Changed = true
				status := "updated"
				if opts.DryRun {
					status = "would_update"
				}
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "host_config",
					Target:  fmt.Sprintf("%s:%s", host, ws),
					Status:  status,
					Details: fmt.Sprintf("reconciled %d file(s): %s", len(drifted), strings.Join(drifted, ", ")),
				})
			}
			if !opts.DryRun {
				if m.HostConfigs == nil {
					m.HostConfigs = map[string]HostConfigRec{}
				}
				for fpath := range rec.Files {
					key := host + ":" + fpath
					m.HostConfigs[key] = HostConfigRec{
						Host:       host,
						ConfigPath: fpath,
						BinaryPath: devmapBin,
						Workspace:  ws,
						UpdatedAt:  time.Now().UTC().Format(time.RFC3339),
					}
					manifestDirty = true
				}
			}
		}

		if wsChanged && !opts.DryRun {
			_, _ = MigrateWorkspaceReceipts(&m, ws)
			updated := m.Workspaces[ws]
			updated.LastConvergedAt = time.Now().UTC().Format(time.RFC3339)
			m.Workspaces[ws] = updated
			manifestDirty = true
		}
	}

	// 4. Reconcile sibling Claude profiles (~/.claude and ~/.claude-*).
	if !opts.SkipProfiles {
		home := opts.HomeDir
		if home == "" {
			home, _ = os.UserHomeDir()
		}
		if home != "" {
			profileDirty := convergeClaudeProfiles(&m, home, devmapBin, opts.DryRun, &report)
			if profileDirty {
				manifestDirty = true
			}
		}
	}

	if manifestDirty {
		report.Changed = true
		if !opts.DryRun {
			if err := SaveManifest(m); err != nil {
				report.OK = false
				report.Errors = append(report.Errors, fmt.Sprintf("save manifest: %v", err))
				return report, err
			}
		}
	}

	if !report.OK {
		return report, errors.New(strings.Join(report.Errors, "; "))
	}
	return report, nil
}

func aliasNeedsUpdate(aliasPath, targetBin, binPath string) bool {
	if runtime.GOOS == "windows" {
		want, err1 := FileSHA256(binPath)
		got, err2 := FileSHA256(aliasPath)
		return err1 == nil && (err2 != nil || got != want)
	}
	kind, err := classifyComponentLink(aliasPath, targetBin)
	if err != nil {
		// Foreign file — do not overwrite user files, let converge report or skip.
		return false
	}
	return kind == devLinkAbsent
}

func resolveConvergeDevmap(prefix, explicit string) string {
	if explicit != "" {
		if _, err := os.Stat(explicit); err == nil {
			return explicit
		}
		return ""
	}
	candidate := filepath.Join(prefix, "bin", rustBinaryName("devmap"))
	if _, err := os.Stat(candidate); err == nil {
		return candidate
	}
	if p, err := exec.LookPath("devmap"); err == nil {
		return p
	}
	return ""
}

func fileExists(path string) bool {
	info, err := os.Stat(path)
	return err == nil && !info.IsDir()
}

func convergeWorkspaceSkills(workspaceRoot, devmapBin string, dryRun bool) (bool, error) {
	loaded, err := skills.Embedded.Load()
	if err != nil {
		return false, err
	}
	res, err := skills.Scaffold(skills.Options{
		Root:      workspaceRoot,
		Skills:    loaded,
		DryRun:    dryRun,
		CheckOnly: dryRun,
		DevmapBin: devmapBin,
	})
	if err != nil {
		return false, err
	}
	return len(res.Files) > 0, nil
}

func convergeWorkspaceAgents(workspaceRoot, devmapBin string, dryRun bool) (bool, error) {
	set, err := agents.Load()
	if err != nil {
		return false, err
	}
	type agentJSON struct {
		Name    string `json:"name"`
		Content string `json:"content"`
	}
	payload := struct {
		Agents []agentJSON `json:"agents"`
		Rules  []agentJSON `json:"rules"`
	}{
		Agents: make([]agentJSON, 0, len(set.Agents)),
		Rules:  make([]agentJSON, 0, len(set.Rules)),
	}
	for _, a := range set.Agents {
		payload.Agents = append(payload.Agents, agentJSON{Name: a.Name, Content: string(a.Content)})
	}
	for _, r := range set.Rules {
		payload.Rules = append(payload.Rules, agentJSON{Name: r.Name, Content: string(r.Content)})
	}
	doc, err := json.Marshal(payload)
	if err != nil {
		return false, err
	}
	args := []string{"agents", "install", "--project-root", workspaceRoot, "--agents-stdin", "--json"}
	if dryRun {
		args = append(args, "--check")
	}
	out, err := runConvergeCommand(devmapBin, args, string(doc), nil)
	if err != nil && !dryRun {
		return false, fmt.Errorf("devmap agents install: %w: %s", err, strings.TrimSpace(string(out)))
	}
	var parsed struct {
		CheckOK   bool     `json:"check_ok"`
		Differing []string `json:"differing"`
		Written   []string `json:"written"`
	}
	if jerr := json.Unmarshal(out, &parsed); jerr == nil {
		if dryRun {
			return !parsed.CheckOK || len(parsed.Differing) > 0, nil
		}
		return len(parsed.Written) > 0, nil
	}
	if err != nil {
		return false, fmt.Errorf("devmap agents install: %w: %s", err, strings.TrimSpace(string(out)))
	}
	return false, nil
}

type claudeProfileDir struct {
	label     string
	configDir string
}

func discoverClaudeProfiles(home string) []claudeProfileDir {
	var profiles []claudeProfileDir
	seen := map[string]bool{}
	add := func(label, dir string) {
		clean := filepath.Clean(dir)
		if seen[clean] {
			return
		}
		if info, err := os.Stat(clean); err != nil || !info.IsDir() {
			return
		}
		seen[clean] = true
		profiles = append(profiles, claudeProfileDir{label: label, configDir: clean})
	}
	if envDir := strings.TrimSpace(os.Getenv("CLAUDE_CONFIG_DIR")); envDir != "" {
		add("claude-code", envDir)
	}
	add("claude-code", filepath.Join(home, ".claude"))

	entries, err := os.ReadDir(home)
	if err == nil {
		var siblings []string
		for _, e := range entries {
			if e.IsDir() && strings.HasPrefix(e.Name(), ".claude-") {
				siblings = append(siblings, e.Name())
			}
		}
		sort.Strings(siblings)
		for _, name := range siblings {
			dir := filepath.Join(home, name)
			if fileExists(filepath.Join(dir, ".claude.json")) ||
				fileExists(filepath.Join(dir, "settings.json")) ||
				isDir(filepath.Join(dir, "plugins")) {
				add(fmt.Sprintf("claude-code (%s)", name), dir)
			}
		}
	}
	return profiles
}

func isDir(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

func convergeClaudeProfiles(m *Manifest, home, devmapBin string, dryRun bool, report *ConvergeReport) bool {
	profiles := discoverClaudeProfiles(home)
	dirty := false
	for _, prof := range profiles {
		cacheRoot := filepath.Join(prof.configDir, "plugins", "cache", "devcouncil", "devmap")
		entries, err := os.ReadDir(cacheRoot)
		if err != nil {
			continue
		}
		for _, e := range entries {
			if !e.IsDir() {
				continue
			}
			pluginDir := filepath.Join(cacheRoot, e.Name())
			digest, derr := ComputePluginContentSHA256(pluginDir)
			if derr != nil {
				continue
			}
			key := prof.label + ":" + pluginDir
			prev, have := m.Plugins[key]
			// Check if plugin content hash drifted from manifest or is unrecorded.
			if !have || prev.ContentSHA256 != digest {
				// If devmap is available and plugin is stale, refresh it via `devmap claude plugin`.
				if devmapBin != "" && have && prev.ContentSHA256 != "" && prev.ContentSHA256 != digest {
					if dryRun {
						report.Changed = true
						report.Actions = append(report.Actions, ConvergeAction{
							Kind:    "plugin",
							Target:  pluginDir,
							Status:  "would_update",
							Details: fmt.Sprintf("plugin content digest drifted in %s", prof.label),
						})
						continue
					}
					if out, err := runConvergeCommand(
						devmapBin,
						[]string{"claude", "plugin", "--out", pluginDir},
						"",
						[]string{"CLAUDE_CONFIG_DIR=" + prof.configDir},
					); err != nil {
						report.Actions = append(report.Actions, ConvergeAction{
							Kind:    "plugin",
							Target:  pluginDir,
							Status:  "skipped",
							Details: fmt.Sprintf("could not refresh plugin: %v (%s)", err, strings.TrimSpace(string(out))),
						})
					} else if newDigest, err := ComputePluginContentSHA256(pluginDir); err == nil {
						digest = newDigest
					}
				}
				dirty = true
				status := "updated"
				if dryRun {
					status = "would_update"
				} else {
					if m.Plugins == nil {
						m.Plugins = map[string]PluginRecord{}
					}
					m.Plugins[key] = PluginRecord{
						Profile:       prof.label,
						Dir:           pluginDir,
						Version:       e.Name(),
						ContentSHA256: digest,
						Origin:        "install_record",
						UpdatedAt:     time.Now().UTC().Format(time.RFC3339),
					}
				}
				report.Actions = append(report.Actions, ConvergeAction{
					Kind:    "plugin",
					Target:  pluginDir,
					Status:  status,
					Details: fmt.Sprintf("recorded plugin content digest for %s", prof.label),
				})
			}
		}
	}
	return dirty
}

// RunConverge implements the `devcouncil converge` CLI entry point.
func RunConverge(args []string) int {
	var (
		dryRun     bool
		jsonOut    bool
		help       bool
		prefix     string
		workspaces []string
	)
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			help = true
		case "--dry-run":
			dryRun = true
		case "--json":
			jsonOut = true
		case "--prefix":
			i++
			if i >= len(args) || args[i] == "" {
				console.Errorln("--prefix needs a directory")
				return 2
			}
			prefix = args[i]
		case "--workspace":
			i++
			if i >= len(args) || args[i] == "" {
				console.Errorln("--workspace needs a directory")
				return 2
			}
			workspaces = append(workspaces, args[i])
		default:
			if strings.HasPrefix(args[i], "--prefix=") {
				prefix = strings.TrimPrefix(args[i], "--prefix=")
				if prefix == "" {
					console.Errorln("--prefix needs a directory")
					return 2
				}
				continue
			}
			if strings.HasPrefix(args[i], "--workspace=") {
				ws := strings.TrimPrefix(args[i], "--workspace=")
				if ws == "" {
					console.Errorln("--workspace needs a directory")
					return 2
				}
				workspaces = append(workspaces, ws)
				continue
			}
			console.Errorf("unknown flag: %s\n", args[i])
			return 2
		}
	}
	if help {
		console.Print(ConvergeHelpText)
		return 0
	}
	report, err := Converge(ConvergeOptions{
		Prefix:     prefix,
		DryRun:     dryRun,
		Workspaces: workspaces,
	})
	if jsonOut {
		if jerr := console.JSON(report); jerr != nil {
			console.Errorln(jerr)
			return 1
		}
	} else {
		if len(report.Actions) == 0 {
			console.Printf("converge: up to date (%s)\n", report.ManifestPath)
		} else {
			for _, a := range report.Actions {
				console.Printf("%-12s %-12s %s (%s)\n", a.Kind, a.Status, a.Target, a.Details)
			}
		}
		for _, e := range report.Errors {
			console.Errorf("converge error: %s\n", e)
		}
	}
	if err != nil || !report.OK {
		return 1
	}
	return 0
}

const convergeCommandOutputLimit = 1 << 20 // 1 MiB

// runConvergeCommand executes a helper binary (such as devmap) with a bounded
// deadline, process-group isolation, and capped combined stdout/stderr output.
func runConvergeCommand(bin string, args []string, stdin string, extraEnv []string) ([]byte, error) {
	ctx, cancel := context.WithTimeout(console.Context(), time.Minute)
	defer cancel()
	// #nosec G204 -- bin is a resolved devmap component path from manifest/PATH.
	cmd := exec.CommandContext(ctx, bin, args...) // nosemgrep: go.lang.security.audit.dangerous-exec-command
	if stdin != "" {
		cmd.Stdin = strings.NewReader(stdin)
	}
	if len(extraEnv) > 0 {
		cmd.Env = append(os.Environ(), extraEnv...)
	}
	cmd.WaitDelay = 2 * time.Second
	proc.EnforceSubprocessInvariants(cmd)
	var out proc.CappedBuffer
	out.Limit = convergeCommandOutputLimit
	cmd.Stdout = &out
	cmd.Stderr = &out
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, func() error { return cmd.Run() })
	if timedOut {
		return nil, fmt.Errorf("timed out after 1m")
	}
	if runErr == nil && out.Overflowed() {
		return out.Bytes(), fmt.Errorf("printed more than %d bytes", out.Limit)
	}
	return out.Bytes(), runErr
}
