package main

import (
	json "encoding/json/v2"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

const (
	recentSessionWindow = 20
	maxSessionReportLen = 8 * 1024 * 1024
	staleSessionTTL     = 24 * time.Hour
	activeRegPrefix     = "reg."
)

// sessionTelemetrySummary matches the unified schema emitted by `devmap doctor`.
type sessionTelemetrySummary struct {
	RecentSessions       int      `json:"recent_sessions"`
	ZeroQuerySessions    int      `json:"zero_query_sessions"`
	ZeroQueryRate        float64  `json:"zero_query_rate"`
	AttributedSessions   int      `json:"attributed_sessions"`
	UnattributedSessions int      `json:"unattributed_sessions"`
	AttributionCoverage  float64  `json:"attribution_coverage"`
	ActiveSessions       int      `json:"active_sessions"`
	HooksWarning         *string  `json:"hooks_warning"`
	ZeroQueryWarning     *string  `json:"zero_query_warning"`
	Warnings             []string `json:"warnings"`
}

// inspectSessionTelemetry performs a strictly read-only inspection of recent
// DevMap session reports, active session registrations, and installed host hook
// profiles. It never creates store or session directories.
func inspectSessionTelemetry(root string) *sessionTelemetrySummary {
	summary := &sessionTelemetrySummary{
		Warnings: []string{},
	}
	sessionsDir := resolveDevmapSessionsDir(root)
	if sessionsDir != "" {
		inspectSessionReports(sessionsDir, summary)
		summary.ActiveSessions = countActiveSessions(filepath.Join(sessionsDir, "active"))
	}
	if summary.RecentSessions > 0 {
		summary.ZeroQueryRate = float64(summary.ZeroQuerySessions) / float64(summary.RecentSessions)
		summary.AttributionCoverage = float64(summary.AttributedSessions) / float64(summary.RecentSessions)
	}
	if summary.ZeroQuerySessions > 0 {
		pct := int(math.Round(summary.ZeroQueryRate * 100))
		w := fmt.Sprintf(
			"%d of %d recent session(s) made zero DevMap queries (%d%%); check SessionStart/UserPromptSubmit hooks and MCP configuration",
			summary.ZeroQuerySessions, summary.RecentSessions, pct,
		)
		summary.ZeroQueryWarning = &w
	}
	if hw := inspectProfileHooksWarning(root); hw != "" {
		summary.HooksWarning = &hw
	}
	if summary.HooksWarning != nil {
		summary.Warnings = append(summary.Warnings, *summary.HooksWarning)
	}
	if summary.ZeroQueryWarning != nil {
		summary.Warnings = append(summary.Warnings, *summary.ZeroQueryWarning)
	}
	return summary
}

func resolveDevmapSessionsDir(root string) string {
	devmapState := filepath.Join(root, ".devmap")
	if info, err := os.Lstat(devmapState); err == nil && info.IsDir() {
		candidate := filepath.Join(devmapState, "codeintel", "sessions")
		if sinfo, err := os.Lstat(candidate); err == nil && sinfo.IsDir() {
			return candidate
		}
	}
	candidate := filepath.Join(root, ".devcouncil", "codeintel", "sessions")
	if sinfo, err := os.Lstat(candidate); err == nil && sinfo.IsDir() {
		return candidate
	}
	return ""
}

type reportFile struct {
	name    string
	modTime time.Time
}

type sessionReportRecord struct {
	SessionID         *string        `json:"session_id"`
	QueryCount        int            `json:"query_count"`
	SessionQueryCount *int           `json:"session_query_count"`
	QueriesBySession  map[string]any `json:"queries_by_session"`
}

func inspectSessionReports(sessionsDir string, summary *sessionTelemetrySummary) {
	entries, err := os.ReadDir(sessionsDir)
	if err != nil {
		return
	}
	var files []reportFile
	for i, entry := range entries {
		if i >= 4096 {
			break
		}
		name := entry.Name()
		if !strings.HasSuffix(name, ".json") || name == "gaps.json" {
			continue
		}
		full := filepath.Join(sessionsDir, name)
		info, err := os.Lstat(full)
		if err != nil || !info.Mode().IsRegular() || info.Size() > maxSessionReportLen {
			continue
		}
		files = append(files, reportFile{name: name, modTime: info.ModTime()})
	}
	sort.Slice(files, func(i, j int) bool {
		if !files[i].modTime.Equal(files[j].modTime) {
			return files[i].modTime.After(files[j].modTime)
		}
		return files[i].name > files[j].name
	})
	limit := min(len(files), recentSessionWindow)
	for _, rf := range files[:limit] {
		raw, err := os.ReadFile(filepath.Join(sessionsDir, rf.name))
		if err != nil || len(raw) > maxSessionReportLen {
			continue
		}
		var rec sessionReportRecord
		if err := json.Unmarshal(raw, &rec); err != nil {
			continue
		}
		summary.RecentSessions++
		primary := rec.QueryCount
		if rec.SessionQueryCount != nil {
			primary = *rec.SessionQueryCount
		}
		if primary == 0 {
			summary.ZeroQuerySessions++
		}
		hasID := rec.SessionID != nil && strings.TrimSpace(*rec.SessionID) != ""
		hasBySession := len(rec.QueriesBySession) > 0
		if hasID || hasBySession {
			summary.AttributedSessions++
		} else {
			summary.UnattributedSessions++
		}
	}
}

func countActiveSessions(activeDir string) int {
	info, err := os.Lstat(activeDir)
	if err != nil || !info.IsDir() {
		return 0
	}
	entries, err := os.ReadDir(activeDir)
	if err != nil {
		return 0
	}
	now := time.Now()
	count := 0
	for i, entry := range entries {
		if i >= 512 {
			break
		}
		name := entry.Name()
		if !strings.HasPrefix(name, activeRegPrefix) || !strings.HasSuffix(name, ".json") {
			continue
		}
		finfo, err := os.Lstat(filepath.Join(activeDir, name))
		if err != nil || !finfo.Mode().IsRegular() {
			continue
		}
		if now.Sub(finfo.ModTime()) <= staleSessionTTL {
			count++
		}
	}
	return count
}

func inspectProfileHooksWarning(root string) string {
	home := os.Getenv("HOME")
	if home == "" {
		return ""
	}
	absRoot, err := filepath.Abs(root)
	if err != nil {
		absRoot = root
	}
	var warnings []string
	if w := checkClaudeProfileHooks(home, absRoot); w != "" {
		warnings = append(warnings, w)
	}
	if w := checkCodexProfileHooks(home, absRoot); w != "" {
		warnings = append(warnings, w)
	}
	if w := checkCursorProfileHooks(home, absRoot); w != "" {
		warnings = append(warnings, w)
	}
	return strings.Join(warnings, "; ")
}

func readJSONObject(path string) (map[string]any, bool, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, false, nil
		}
		return nil, false, err
	}
	var obj map[string]any
	if err := json.Unmarshal(raw, &obj); err != nil {
		return nil, true, fmt.Errorf("%s is not JSON: %w", path, err)
	}
	return obj, true, nil
}

func jsonHasDevmapHook(doc map[string]any, event string) bool {
	hooks, ok := doc["hooks"].(map[string]any)
	if !ok {
		return false
	}
	entry, ok := hooks[event]
	if !ok {
		return false
	}
	encoded, err := json.Marshal(entry)
	if err != nil {
		return false
	}
	return strings.Contains(string(encoded), "devmap")
}

func jsonHasPluginHook(doc map[string]any, event string) bool {
	hooks, ok := doc["hooks"].(map[string]any)
	if !ok {
		return false
	}
	entry, ok := hooks[event]
	if !ok {
		return false
	}
	if arr, ok := entry.([]any); ok {
		return len(arr) > 0
	}
	return entry != nil
}

func claudeConfigDir(home string) (configDir string, globalConfig string) {
	if custom := strings.TrimSpace(os.Getenv("CLAUDE_CONFIG_DIR")); custom != "" {
		return custom, filepath.Join(custom, ".claude.json")
	}
	return filepath.Join(home, ".claude"), filepath.Join(home, ".claude.json")
}

func checkClaudeProfileHooks(home, cwd string) string {
	required := []string{"SessionStart", "UserPromptSubmit", "SessionEnd"}
	configDir, global := claudeConfigDir(home)
	doc, exists, err := readJSONObject(global)
	if err != nil {
		return fmt.Sprintf("cannot tell whether this Claude Code profile registers the Dev Map MCP server (%v); its hooks are unchecked", err)
	}
	if !exists {
		return ""
	}
	hasDevmapServer := func(m any) bool {
		servers, ok := m.(map[string]any)
		if !ok {
			return false
		}
		_, found := servers["devmap"]
		return found
	}
	registered := hasDevmapServer(doc["mcpServers"])
	if !registered {
		if projects, ok := doc["projects"].(map[string]any); ok {
			if proj, ok := projects[cwd].(map[string]any); ok {
				registered = hasDevmapServer(proj["mcpServers"])
			}
		}
	}
	if !registered {
		return ""
	}

	covered := map[string]bool{}
	settings := []string{
		filepath.Join(configDir, "settings.json"),
		filepath.Join(cwd, ".claude", "settings.json"),
		filepath.Join(cwd, ".claude", "settings.local.json"),
	}
	for _, p := range settings {
		sdoc, exists, err := readJSONObject(p)
		if err != nil {
			return fmt.Sprintf("cannot read %v; whether this Claude Code profile loads the Dev Map hooks is unchecked", err)
		}
		if !exists {
			continue
		}
		for _, ev := range required {
			if jsonHasDevmapHook(sdoc, ev) {
				covered[ev] = true
			}
		}
	}
	// Check enabled devmap plugin hooks.json if present.
	if sdoc, exists, err := readJSONObject(filepath.Join(configDir, "settings.json")); err == nil && exists {
		if enabled, ok := sdoc["enabledPlugins"].(map[string]any); ok {
			for key, val := range enabled {
				if b, ok := val.(bool); ok && b && strings.HasPrefix(key, "devmap@") {
					if inst, ok2, err2 := readJSONObject(filepath.Join(configDir, "plugins", "installed_plugins.json")); err2 == nil && ok2 {
						if plugins, ok3 := inst["plugins"].(map[string]any); ok3 {
							if entries, ok4 := plugins[key].([]any); ok4 {
								for _, item := range entries {
									if rec, ok5 := item.(map[string]any); ok5 {
										if installPath, ok6 := rec["installPath"].(string); ok6 && installPath != "" {
											hdoc, hexists, herr := readJSONObject(filepath.Join(installPath, "hooks", "hooks.json"))
											if herr != nil {
												return fmt.Sprintf("cannot read %v; whether this Claude Code profile loads the Dev Map hooks is unchecked", herr)
											}
											if hexists {
												for _, ev := range required {
													if jsonHasPluginHook(hdoc, ev) {
														covered[ev] = true
													}
												}
											}
										}
									}
								}
							}
						}
					}
				}
			}
		}
	}

	var missing []string
	for _, ev := range required {
		if !covered[ev] {
			missing = append(missing, ev+" hook")
		}
	}
	if len(missing) == 0 {
		return ""
	}
	return fmt.Sprintf(
		"the Claude Code profile at %s registers the Dev Map MCP server (%s) but is missing Dev Map %s",
		configDir, global, strings.Join(missing, ", "),
	)
}

func checkCodexProfileHooks(home, cwd string) string {
	required := []string{"SessionStart", "UserPromptSubmit", "SessionEnd"}
	configs := []string{
		filepath.Join(cwd, ".codex", "config.toml"),
		filepath.Join(home, ".codex", "config.toml"),
	}
	registered := false
	for _, p := range configs {
		raw, err := os.ReadFile(p)
		if err != nil {
			continue
		}
		text := string(raw)
		if strings.Contains(text, "[mcp_servers.devmap]") || strings.Contains(text, "[mcp_servers.\"devmap\"]") {
			registered = true
			break
		}
	}
	if !registered {
		return ""
	}
	covered := map[string]bool{}
	hookFiles := []string{
		filepath.Join(cwd, ".codex-plugin", "hooks", "hooks.json"),
		filepath.Join(home, ".codex", "hooks.json"),
	}
	for _, p := range hookFiles {
		hdoc, exists, err := readJSONObject(p)
		if err != nil {
			return fmt.Sprintf("cannot read %v; whether Codex loads the Dev Map hooks is unchecked", err)
		}
		if !exists {
			continue
		}
		for _, ev := range required {
			if jsonHasDevmapHook(hdoc, ev) {
				covered[ev] = true
			}
		}
	}
	var missing []string
	for _, ev := range required {
		if !covered[ev] {
			missing = append(missing, ev+" hook")
		}
	}
	if len(missing) == 0 {
		return ""
	}
	return fmt.Sprintf(
		"Codex registers the Dev Map MCP server but is missing Dev Map %s in .codex-plugin/hooks/hooks.json or ~/.codex/hooks.json; run `devmap integrate --host codex`",
		strings.Join(missing, ", "),
	)
}

func checkCursorProfileHooks(home, cwd string) string {
	required := [][2]string{
		{"sessionStart", "SessionStart"},
		{"sessionEnd", "SessionEnd"},
	}
	configs := []string{
		filepath.Join(cwd, ".cursor", "mcp.json"),
		filepath.Join(home, ".cursor", "mcp.json"),
	}
	registered := false
	for _, p := range configs {
		doc, exists, err := readJSONObject(p)
		if err != nil || !exists {
			continue
		}
		if servers, ok := doc["mcpServers"].(map[string]any); ok {
			if _, found := servers["devmap"]; found {
				registered = true
				break
			}
		}
	}
	if !registered {
		return ""
	}
	covered := map[string]bool{}
	hookFiles := []string{
		filepath.Join(cwd, ".cursor", "hooks.json"),
		filepath.Join(home, ".cursor", "hooks.json"),
	}
	for _, p := range hookFiles {
		hdoc, exists, err := readJSONObject(p)
		if err != nil {
			return fmt.Sprintf("cannot read %v; whether Cursor loads the Dev Map hooks is unchecked", err)
		}
		if !exists {
			continue
		}
		for _, pair := range required {
			if jsonHasDevmapHook(hdoc, pair[0]) || jsonHasDevmapHook(hdoc, pair[1]) {
				covered[pair[1]] = true
			}
		}
	}
	var missing []string
	for _, pair := range required {
		if !covered[pair[1]] {
			missing = append(missing, pair[1]+" hook")
		}
	}
	if len(missing) == 0 {
		return ""
	}
	return fmt.Sprintf(
		"Cursor registers the Dev Map MCP server but is missing Dev Map %s in .cursor/hooks.json or ~/.cursor/hooks.json; run `devmap integrate --host cursor`",
		strings.Join(missing, ", "),
	)
}
