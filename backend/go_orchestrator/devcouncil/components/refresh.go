package components

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/integrate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
)

// RefreshReport summarizes what the post-install refresh phase updated.
// Refresh is strictly scoped to assets with existing receipts or managed
// markers so user-authored host configs are never modified.
type RefreshReport struct {
	Skipped   bool     `json:"skipped,omitempty"`
	Reason    string   `json:"reason,omitempty"`
	Refreshed []string `json:"refreshed,omitempty"`
	Notes     []string `json:"notes,omitempty"`
	Errors    []string `json:"errors,omitempty"`
}

func runRefresh(prefix string, opts Options) RefreshReport {
	if opts.RefreshFunc != nil {
		return opts.RefreshFunc(prefix, opts)
	}
	return refreshInstalledAssets(prefix, opts)
}

// PrintRefreshReport prints the human-readable refresh summary to stderr.
func PrintRefreshReport(r RefreshReport) {
	if r.Skipped {
		console.Errorf("post-install refresh: skipped (%s)\n", r.Reason)
		return
	}
	if len(r.Refreshed) > 0 {
		console.Errorf("post-install refresh: updated %s\n", strings.Join(r.Refreshed, ", "))
	}
	for _, note := range r.Notes {
		console.Errorf("post-install refresh note: %s\n", note)
	}
	for _, errMsg := range r.Errors {
		console.Errorf("post-install refresh warning: %s\n", errMsg)
	}
}

func refreshInstalledAssets(prefix string, opts Options) RefreshReport {
	var report RefreshReport
	bindir := filepath.Join(prefix, "bin")

	devmapBin := filepath.Join(bindir, rustBinaryName("devmap"))
	if _, err := os.Stat(devmapBin); err != nil {
		if found, lerr := opts.lookPath()(rustBinaryName("devmap")); lerr == nil {
			devmapBin = found
		} else {
			devmapBin = ""
		}
	}
	hostBin := resolveRefreshHostBin(bindir, opts.lookPath(), os.Executable)

	root := opts.RefreshRoot
	if root == "" {
		if wd, err := os.Getwd(); err == nil {
			root = wd
		}
	}

	if root != "" {
		// 1. Refresh recorded host MCP configs (.devcouncil-integrate-<host>.json).
		hosts := recordedIntegrateHosts(root)
		for _, host := range hosts {
			if devmapBin == "" {
				report.Notes = append(report.Notes, fmt.Sprintf("skipped integrate:%s refresh (devmap binary not found)", host))
				continue
			}
			if hostBin == "" {
				report.Notes = append(report.Notes, fmt.Sprintf("skipped integrate:%s refresh (devcouncil host binary not found)", host))
				continue
			}
			_, err := integrate.Run(integrate.Options{
				Root:          root,
				Host:          host,
				Mode:          integrate.ModeApply,
				DevmapBin:     devmapBin,
				SelfBin:       hostBin,
				DevmapCommand: devmapBin,
			})
			if err != nil {
				report.Errors = append(report.Errors, fmt.Sprintf("integrate:%s: %v", host, err))
			} else {
				report.Refreshed = append(report.Refreshed, "integrate:"+host)
			}
		}

		// 2. Refresh embedded skills when .devcouncil-skills.json exists.
		skillsReceipt := filepath.Join(root, ".devcouncil-skills.json")
		if info, err := os.Stat(skillsReceipt); err == nil && !info.IsDir() {
			dests := existingSkillDestinations(root, skillsReceipt)
			if len(dests) > 0 {
				if devmapBin == "" {
					report.Notes = append(report.Notes, "skipped skills refresh (devmap binary not found)")
				} else {
					loaded, err := skills.Embedded.Load()
					if err != nil {
						report.Errors = append(report.Errors, fmt.Sprintf("skills (domain): %v", err))
					} else if _, err := skills.Scaffold(skills.Options{
						Root:         root,
						Skills:       loaded,
						Destinations: dests,
						DevmapBin:    devmapBin,
					}); err != nil {
						report.Errors = append(report.Errors, fmt.Sprintf("skills (domain): %v", err))
					} else {
						report.Refreshed = append(report.Refreshed, "skills:domain")
					}

					args := []string{"skills", "install", "--root", root}
					for _, d := range dests {
						args = append(args, "--dest", d)
					}
					if err := opts.runner().Run(devmapBin, args, root, nil); err != nil {
						report.Errors = append(report.Errors, fmt.Sprintf("skills (devmap): %v", err))
					} else {
						report.Refreshed = append(report.Refreshed, "skills:devmap")
					}
				}
			}
		}

		// 3. Refresh embedded Antigravity agents when .devcouncil-agents.json exists.
		agentsReceipt := filepath.Join(root, ".devcouncil-agents.json")
		if info, err := os.Stat(agentsReceipt); err == nil && !info.IsDir() {
			if devmapBin == "" {
				report.Notes = append(report.Notes, "skipped agents refresh (devmap binary not found)")
			} else if lib, err := agents.Load(); err != nil {
				report.Errors = append(report.Errors, fmt.Sprintf("agents: %v", err))
			} else {
				agentFiles := make([]devmap.AgentFile, len(lib.Agents))
				for i, f := range lib.Agents {
					agentFiles[i] = devmap.AgentFile{Name: f.Name, Content: string(f.Content)}
				}
				ruleFiles := make([]devmap.AgentFile, len(lib.Rules))
				for i, f := range lib.Rules {
					ruleFiles[i] = devmap.AgentFile{Name: f.Name, Content: string(f.Content)}
				}
				if _, err := devmap.New(devmapBin, root).InstallAgents(context.Background(), agentFiles, ruleFiles, devmap.InstallApply); err != nil {
					report.Errors = append(report.Errors, fmt.Sprintf("agents: %v", err))
				} else {
					report.Refreshed = append(report.Refreshed, "agents")
				}
			}
		}
	}

	// 4. Refresh managed Claude Code DevMap plugins across Claude profiles.
	home := opts.RefreshHome
	if home == "" {
		home, _ = os.UserHomeDir()
	}
	if home != "" {
		marketplaces := discoverManagedClaudePluginDirs(home)
		for _, dir := range marketplaces {
			if devmapBin == "" {
				report.Notes = append(report.Notes, fmt.Sprintf("skipped claude-plugin refresh for %s (devmap binary not found)", dir))
				continue
			}
			if err := opts.runner().Run(devmapBin, []string{"claude", "plugin", "--out", dir}, "", nil); err != nil {
				report.Errors = append(report.Errors, fmt.Sprintf("claude-plugin (%s): %v", dir, err))
			} else {
				report.Refreshed = append(report.Refreshed, "claude-plugin:"+dir)
			}
		}
	}

	return report
}

// resolveRefreshHostBin locates a real `devcouncil` host binary for
// post-install host MCP refresh: first under `<prefix>/bin`, then on PATH, and
// finally `os.Executable()` only when it is actually the `devcouncil` host
// (`devcouncil`, `devc`, or `dev`) — never the temporary `dcinstall` bootstrap.
func resolveRefreshHostBin(bindir string, lookPath func(string) (string, error), executable func() (string, error)) string {
	hostName := hostBinaryName()
	cand := filepath.Join(bindir, hostName)
	if info, err := os.Stat(cand); err == nil && !info.IsDir() {
		if abs, aerr := filepath.Abs(cand); aerr == nil {
			return abs
		}
		return cand
	}
	if lookPath != nil {
		if found, err := lookPath(hostName); err == nil && strings.TrimSpace(found) != "" {
			if abs, aerr := filepath.Abs(found); aerr == nil {
				return abs
			}
			return found
		}
	}
	if executable != nil {
		if exe, err := executable(); err == nil && isRefreshHostExecutable(exe) {
			if abs, aerr := filepath.Abs(exe); aerr == nil {
				return abs
			}
			return exe
		}
	}
	return ""
}

func isRefreshHostExecutable(path string) bool {
	base := strings.TrimSpace(path)
	if i := strings.LastIndexAny(base, `/\`); i >= 0 {
		base = base[i+1:]
	}
	base = strings.TrimSuffix(strings.ToLower(base), ".exe")
	switch base {
	case "devcouncil", "devc", "dev":
		return true
	default:
		return false
	}
}

// recordedIntegrateHosts returns sorted host names that have a valid
// `.devcouncil-integrate-<host>.json` receipt in root.
func recordedIntegrateHosts(root string) []string {
	entries, err := os.ReadDir(root)
	if err != nil {
		return nil
	}
	const prefix = ".devcouncil-integrate-"
	const suffix = ".json"
	var hosts []string
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		name := e.Name()
		if !strings.HasPrefix(name, prefix) || !strings.HasSuffix(name, suffix) {
			continue
		}
		host := strings.TrimSuffix(strings.TrimPrefix(name, prefix), suffix)
		if host == "" {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(root, name))
		if err != nil {
			continue
		}
		var parsed struct {
			Schema int    `json:"schema"`
			Host   string `json:"host"`
		}
		if err := json.Unmarshal(raw, &parsed); err != nil || parsed.Schema != 1 || parsed.Host != host {
			continue
		}
		hosts = append(hosts, host)
	}
	slices.Sort(hosts)
	return hosts
}

// existingSkillDestinations returns skill layout roots recorded in the skills
// receipt (or default destinations that already exist on disk).
func existingSkillDestinations(root, receiptPath string) []string {
	seen := map[string]bool{}
	var dests []string
	add := func(d string) {
		d = filepath.ToSlash(strings.TrimSpace(d))
		if d == "" || seen[d] {
			return
		}
		if info, err := os.Stat(filepath.Join(root, filepath.FromSlash(d))); err == nil && info.IsDir() {
			seen[d] = true
			dests = append(dests, d)
		}
	}
	if raw, err := os.ReadFile(receiptPath); err == nil {
		var parsed struct {
			Files map[string]string `json:"files"`
		}
		if err := json.Unmarshal(raw, &parsed); err == nil {
			for rel := range parsed.Files {
				parts := strings.Split(filepath.ToSlash(rel), "/")
				if len(parts) >= 3 && parts[len(parts)-1] == "SKILL.md" {
					add(strings.Join(parts[:len(parts)-2], "/"))
				}
			}
		}
	}
	for _, def := range []string{".claude/skills", ".cursor/skills", ".agents/skills"} {
		add(def)
	}
	slices.Sort(dests)
	return dests
}

// discoverManagedClaudePluginDirs finds existing local-directory marketplace
// roots for the managed `devmap-local` Claude plugin across ~/.claude,
// $CLAUDE_CONFIG_DIR, and sibling ~/.claude-* profiles.
func discoverManagedClaudePluginDirs(home string) []string {
	var profiles []string
	if envDir := strings.TrimSpace(os.Getenv("CLAUDE_CONFIG_DIR")); envDir != "" {
		profiles = append(profiles, envDir)
	}
	profiles = append(profiles, filepath.Join(home, ".claude"))
	if entries, err := os.ReadDir(home); err == nil {
		for _, e := range entries {
			if e.IsDir() && strings.HasPrefix(e.Name(), ".claude-") {
				profiles = append(profiles, filepath.Join(home, e.Name()))
			}
		}
	}

	seen := map[string]bool{}
	var out []string
	addMarketplace := func(dir string) {
		dir = filepath.Clean(dir)
		if dir == "" || seen[dir] {
			return
		}
		// Only refresh directories that already contain a managed DevMap plugin layout.
		pluginDir := filepath.Join(dir, "devmap")
		if _, err := os.Stat(filepath.Join(pluginDir, ".claude-plugin", "plugin.json")); err != nil {
			if _, err2 := os.Stat(filepath.Join(pluginDir, "hooks", "hooks.json")); err2 != nil {
				return
			}
		}
		seen[dir] = true
		out = append(out, dir)
	}

	for _, profile := range profiles {
		knownPath := filepath.Join(profile, "plugins", "known_marketplaces.json")
		raw, err := os.ReadFile(knownPath)
		if err != nil {
			continue
		}
		var known map[string]struct {
			Source struct {
				Source string `json:"source"`
				Path   string `json:"path"`
			} `json:"source"`
			InstallLocation string `json:"installLocation"`
		}
		if err := json.Unmarshal(raw, &known); err != nil {
			continue
		}
		entry, ok := known["devmap-local"]
		if !ok {
			continue
		}
		if entry.Source.Source == "directory" && entry.Source.Path != "" {
			addMarketplace(entry.Source.Path)
		} else if entry.InstallLocation != "" {
			addMarketplace(entry.InstallLocation)
		}
	}
	slices.Sort(out)
	return out
}
