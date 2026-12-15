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
			if devmapBin == "" {
				report.Notes = append(report.Notes, "skipped skills refresh (devmap binary not found)")
			} else {
				loaded, err := skills.Embedded.Load()
				if err != nil {
					report.Errors = append(report.Errors, fmt.Sprintf("skills (domain): %v", err))
				} else {
					domainDests := recordedDomainSkillDestinations(skillsReceipt, loaded)
					if len(domainDests) > 0 {
						if _, err := skills.Scaffold(skills.Options{
							Root:         root,
							Skills:       loaded,
							Destinations: domainDests,
							DevmapBin:    devmapBin,
						}); err != nil {
							report.Errors = append(report.Errors, fmt.Sprintf("skills (domain): %v", err))
						} else {
							report.Refreshed = append(report.Refreshed, "skills:domain")
						}
					}
				}

				res, err := devmap.New(devmapBin, root).RefreshDevmapSkills(context.Background(), nil, devmap.InstallApply)
				if err != nil {
					report.Errors = append(report.Errors, fmt.Sprintf("skills (devmap): %v", err))
				} else {
					report.Notes = append(report.Notes, res.Notes...)
					if res.Matched > 0 || len(res.Written) > 0 {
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
	if home != "" && devmapBin != "" {
		clientRoot := root
		if clientRoot == "" {
			clientRoot = home
		}
		res, err := devmap.New(devmapBin, clientRoot).RefreshClaudePlugins(context.Background(), home, "")
		if err != nil {
			report.Errors = append(report.Errors, fmt.Sprintf("claude-plugin: %v", err))
		} else {
			for _, dir := range res.Refreshed {
				report.Refreshed = append(report.Refreshed, "claude-plugin:"+dir)
			}
			report.Notes = append(report.Notes, res.Notes...)
			for _, errMsg := range res.Errors {
				report.Errors = append(report.Errors, "claude-plugin: "+errMsg)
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

// recordedDomainSkillDestinations returns skill layout roots recorded in the
// skills receipt for DevCouncil's embedded domain skills. Unrecorded
// directories on disk are never added, and DevMap-only entries are ignored so
// `skills.Scaffold` is skipped when no domain skills appear in the receipt.
func recordedDomainSkillDestinations(receiptPath string, domainSkills []skills.Skill) []string {
	domainNames := make(map[string]bool, len(domainSkills))
	for _, sk := range domainSkills {
		domainNames[sk.Name] = true
	}
	if len(domainNames) == 0 {
		return nil
	}
	raw, err := os.ReadFile(receiptPath)
	if err != nil {
		return nil
	}
	var parsed struct {
		Schema int               `json:"schema"`
		Files  map[string]string `json:"files"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil || parsed.Schema != 1 {
		return nil
	}
	seen := map[string]bool{}
	var dests []string
	for rel := range parsed.Files {
		parts := strings.Split(filepath.ToSlash(rel), "/")
		if len(parts) < 3 || parts[len(parts)-1] != "SKILL.md" {
			continue
		}
		skillName := parts[len(parts)-2]
		if !domainNames[skillName] {
			continue
		}
		dest := strings.TrimSpace(strings.Join(parts[:len(parts)-2], "/"))
		if dest == "" || seen[dest] {
			continue
		}
		seen[dest] = true
		dests = append(dests, dest)
	}
	slices.Sort(dests)
	return dests
}
