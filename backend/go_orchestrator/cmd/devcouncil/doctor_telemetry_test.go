package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestInspectSessionTelemetryIsReadOnlyOnEmptyRoot(t *testing.T) {
	home := t.TempDir()
	root := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("CLAUDE_CONFIG_DIR", "")

	summary := inspectSessionTelemetry(root)
	if summary.RecentSessions != 0 || summary.ZeroQuerySessions != 0 || summary.ActiveSessions != 0 {
		t.Fatalf("expected empty telemetry, got %+v", summary)
	}
	if summary.ZeroQueryWarning != nil || summary.HooksWarning != nil {
		t.Fatalf("expected no warnings on empty root, got %+v", summary)
	}
	for _, dir := range []string{".devcouncil", ".devmap"} {
		if _, err := os.Stat(filepath.Join(root, dir)); !os.IsNotExist(err) {
			t.Fatalf("inspectSessionTelemetry must be strictly read-only, created %s", dir)
		}
	}
}

func TestInspectSessionTelemetryReportsZeroQueryAndAttributionAndMissingHooks(t *testing.T) {
	home := t.TempDir()
	root := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("CLAUDE_CONFIG_DIR", "")

	sessionsDir := filepath.Join(root, ".devcouncil", "codeintel", "sessions")
	activeDir := filepath.Join(sessionsDir, "active")
	if err := os.MkdirAll(activeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	// One attributed queried session, one attributed zero-query session (even with shared query_count=4),
	// and one unattributed queried session.
	reports := map[string]string{
		"session-1.json": `{"session_id":"s1","query_count":3,"session_query_count":3,"queries_by_session":{"s1":3}}`,
		"session-2.json": `{"session_id":"s2","query_count":4,"session_query_count":0,"queries_by_session":{"other":4}}`,
		"session-3.json": `{"session_id":null,"query_count":2,"session_query_count":null,"queries_by_session":{}}`,
	}
	for name, body := range reports {
		if err := os.WriteFile(filepath.Join(sessionsDir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(activeDir, "reg.cursor.json"), []byte(`{"session_id":"cursor-1"}`), 0o644); err != nil {
		t.Fatal(err)
	}

	// Register Claude MCP without SessionStart/UserPromptSubmit/SessionEnd hooks.
	if err := os.WriteFile(filepath.Join(home, ".claude.json"), []byte(`{"mcpServers":{"devmap":{"command":"devmap","args":["mcp"]}}}`), 0o644); err != nil {
		t.Fatal(err)
	}

	summary := inspectSessionTelemetry(root)
	if summary.RecentSessions != 3 {
		t.Fatalf("recent_sessions = %d, want 3", summary.RecentSessions)
	}
	if summary.ZeroQuerySessions != 1 {
		t.Fatalf("zero_query_sessions = %d, want 1", summary.ZeroQuerySessions)
	}
	if summary.AttributedSessions != 2 || summary.UnattributedSessions != 1 {
		t.Fatalf("attributed=%d unattributed=%d, want 2 and 1", summary.AttributedSessions, summary.UnattributedSessions)
	}
	if summary.ActiveSessions != 1 {
		t.Fatalf("active_sessions = %d, want 1", summary.ActiveSessions)
	}
	if summary.ZeroQueryWarning == nil || !strings.Contains(*summary.ZeroQueryWarning, "1 of 3 recent session(s)") {
		t.Fatalf("unexpected zero_query_warning: %v", summary.ZeroQueryWarning)
	}
	if summary.HooksWarning == nil ||
		!strings.Contains(*summary.HooksWarning, "SessionStart") ||
		!strings.Contains(*summary.HooksWarning, "UserPromptSubmit") ||
		!strings.Contains(*summary.HooksWarning, "SessionEnd") {
		t.Fatalf("unexpected hooks_warning: %v", summary.HooksWarning)
	}
	if len(summary.Warnings) != 2 {
		t.Fatalf("warnings = %v, want 2 entries", summary.Warnings)
	}
}
