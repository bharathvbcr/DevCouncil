//go:build unix

package main

import (
	"bytes"
	json "encoding/json/v2"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func writeExecutableScript(t *testing.T, dir, name, body string) string {
	t.Helper()
	p := filepath.Join(dir, name)
	if err := os.WriteFile(p, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	return p
}

func captureStdout(t *testing.T, fn func() int) (int, string) {
	t.Helper()
	orig := os.Stdout
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = w
	done := make(chan string, 1)
	go func() {
		var buf bytes.Buffer
		_, _ = io.Copy(&buf, r)
		done <- buf.String()
	}()
	code := fn()
	_ = w.Close()
	os.Stdout = orig
	out := <-done
	_ = r.Close()
	return code, out
}

func TestDoctorSurfacesHostConfigWarningsInJSONAndText(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	argsFile := filepath.Join(binDir, "seen-args.txt")

	fakeDevmap := writeExecutableScript(t, binDir, "devmap", `#!/bin/sh
printf '%s\n' "$@" > "`+argsFile+`"
cat <<'EOF'
{
  "missing_binary_warning": "host MCP config names a devmap path that is not a file: /missing/devmap",
  "binary_skew_warning": "multiple devmap binaries on PATH/host configs",
  "host_command_defect_warning": "warp-mcp.json: \"./devmap\" is relative",
  "duplicate_mcp_registration_warning": "warp loads duplicate devmap"
}
EOF
`)
	t.Setenv("DEVMAP_BIN", fakeDevmap)

	// JSON output
	_, jsonOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root, "--json"})
	})

	var rep doctorReport
	if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
		t.Fatalf("doctor --json output is not valid JSON (%v):\n%s", err, jsonOut)
	}
	if rep.HostConfig == nil {
		t.Fatalf("expected host_config in JSON output:\n%s", jsonOut)
	}
	if !strings.Contains(rep.HostConfig.MissingBinaryWarning, "/missing/devmap") {
		t.Errorf("missing_binary_warning = %q", rep.HostConfig.MissingBinaryWarning)
	}
	if !strings.Contains(rep.HostConfig.BinarySkewWarning, "multiple devmap binaries") {
		t.Errorf("binary_skew_warning = %q", rep.HostConfig.BinarySkewWarning)
	}
	if !strings.Contains(rep.HostConfig.HostCommandDefectWarning, "warp-mcp.json") {
		t.Errorf("host_command_defect_warning = %q", rep.HostConfig.HostCommandDefectWarning)
	}
	if !strings.Contains(rep.HostConfig.DuplicateMCPRegistrationWarning, "warp loads duplicate") {
		t.Errorf("duplicate_mcp_registration_warning = %q", rep.HostConfig.DuplicateMCPRegistrationWarning)
	}
	if len(rep.HostWarnings) != 4 {
		t.Errorf("len(host_warnings) = %d, want 4: %v", len(rep.HostWarnings), rep.HostWarnings)
	}

	// Verify devmap was invoked with `--root <root> doctor --json`.
	seenBytes, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("read seen args: %v", err)
	}
	wantArgs := strings.Join([]string{"--root", root, "doctor", "--json"}, "\n") + "\n"
	if string(seenBytes) != wantArgs {
		t.Errorf("devmap args =\n%s\nwant:\n%s", string(seenBytes), wantArgs)
	}

	// Text output
	_, textOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root})
	})
	for _, want := range []string{
		"host warning: missing binary:",
		"host warning: binary skew:",
		"host warning: host command defect:",
		"host warning: duplicate MCP registration:",
	} {
		if !strings.Contains(textOut, want) {
			t.Errorf("text output missing %q:\n%s", want, textOut)
		}
	}
}

func TestDoctorReportsMissingDevmapAsClearProblem(t *testing.T) {
	root := t.TempDir()
	t.Setenv("DEVMAP_BIN", filepath.Join(t.TempDir(), "no-such-devmap"))

	code, jsonOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root, "--json"})
	})
	if code != 1 {
		t.Fatalf("exit code = %d, want 1", code)
	}

	var rep doctorReport
	if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
		t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
	}
	if rep.OK {
		t.Fatalf("expected ok=false when devmap is missing: %+v", rep)
	}
	var found bool
	for _, p := range rep.Problems {
		if strings.Contains(p, "host config:") {
			found = true
			break
		}
	}
	if !found {
		t.Errorf("expected clear host config problem in problems, got: %v", rep.Problems)
	}
}

func TestInspectHostConfigBoundsSlowDevmapWithTimeout(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	slowDevmap := writeExecutableScript(t, binDir, "devmap", "#!/bin/sh\nexec /bin/sleep 10\n")
	t.Setenv("DEVMAP_BIN", slowDevmap)

	start := time.Now()
	_, _, err := inspectHostConfig(t.Context(), root, 250*time.Millisecond)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("expected timeout error from slow devmap")
	}
	if !strings.Contains(err.Error(), "timed out") {
		t.Errorf("error = %q, want mention of timed out", err.Error())
	}
	if elapsed > 4*time.Second {
		t.Errorf("inspectHostConfig took %s; timeout did not bound subprocess", elapsed)
	}
}

func TestInspectHostConfigRejectsNullJSON(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	nullDevmap := writeExecutableScript(t, binDir, "devmap", "#!/bin/sh\nprintf 'null\\n'\n")
	t.Setenv("DEVMAP_BIN", nullDevmap)

	_, _, err := inspectHostConfig(t.Context(), root, 5*time.Second)
	if err == nil {
		t.Fatal("expected error when devmap doctor prints JSON null")
	}
	if !strings.Contains(err.Error(), "expected object, got null") {
		t.Errorf("error = %q, want mention of expected object, got null", err.Error())
	}
}

func TestInspectHostConfigRejectsOversizedStdout(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	// Emit > 1 MiB of spaces followed by "{}" so the cap triggers cleanly.
	loudDevmap := writeExecutableScript(t, binDir, "devmap", "#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\0' ' '\nprintf '{}'\n")
	t.Setenv("DEVMAP_BIN", loudDevmap)

	_, _, err := inspectHostConfig(t.Context(), root, 5*time.Second)
	if err == nil {
		t.Fatal("expected error when devmap doctor exceeds stdout cap")
	}
	if !strings.Contains(err.Error(), "exceeded") {
		t.Errorf("error = %q, want mention of exceeded", err.Error())
	}
}

func TestDoctorSanitizesTerminalControlsInTextOutput(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	escDevmap := writeExecutableScript(t, binDir, "devmap", `#!/bin/sh
cat <<'EOF'
{
  "missing_binary_warning": "bad path: \u001b[31mSPOOF\u001b[0m\nspoofed-line"
}
EOF
`)
	t.Setenv("DEVMAP_BIN", escDevmap)

	_, textOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root})
	})
	if strings.Contains(textOut, "\x1b") {
		t.Errorf("text output contains raw ESC control byte:\n%q", textOut)
	}
	if !strings.Contains(textOut, `\x1b[31mSPOOF\x1b[0m spoofed-line`) {
		t.Errorf("text output did not sanitize control characters as expected:\n%q", textOut)
	}
}

func writeFakeDevmapDoctor(t *testing.T, dir, body string) string {
	t.Helper()
	path := filepath.Join(dir, "fake-devmap")
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"+body+"\n"), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return path
}

func TestInspectDevmapStoreSkipsWhenAbsent(t *testing.T) {
	root := t.TempDir()
	var report doctorReport
	inspectDevmapStore(t.Context(), root, &report)
	if report.DevmapDB != "" {
		t.Fatalf("expected empty DevmapDB when store is absent, got %q", report.DevmapDB)
	}
	if len(report.Problems) != 0 {
		t.Fatalf("expected no problems when devmap store is absent, got %v", report.Problems)
	}
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if _, err := os.Stat(dbPath); !os.IsNotExist(err) {
		t.Fatalf("doctor must not create devmap.sqlite, stat err = %v", err)
	}
}

func TestInspectDevmapStoreReportsHealthyStore(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
		t.Fatalf("write db: %v", err)
	}
	fakeBin := writeFakeDevmapDoctor(t, binDir, `echo '{"search_index_damaged":false,"search_index_warning":null}'`)
	t.Setenv("DEVMAP_BIN", fakeBin)

	var report doctorReport
	inspectDevmapStore(t.Context(), root, &report)
	if report.DevmapDB != dbPath {
		t.Fatalf("DevmapDB = %q, want %q", report.DevmapDB, dbPath)
	}
	if report.DevmapSearchIndexDamaged {
		t.Fatalf("expected DevmapSearchIndexDamaged=false")
	}
	if len(report.Problems) != 0 {
		t.Fatalf("expected no problems for healthy devmap store, got %v", report.Problems)
	}
}

func TestDoctorReportsCorruptDevmapFtsAndExitsOne(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	dbPath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if err := os.WriteFile(dbPath, []byte("corrupt-fts"), 0o644); err != nil {
		t.Fatalf("write db: %v", err)
	}
	fakeBin := writeFakeDevmapDoctor(
		t,
		binDir,
		`echo '{"search_index_damaged":true,"search_index_warning":"the full-text index (nodes_fts) could not be read; rebuild the full-text index with devmap repair --fts"}'`,
	)
	t.Setenv("DEVMAP_BIN", fakeBin)

	report := inspectStore(root, false)
	if report.OK {
		t.Fatalf("expected report.OK=false on corrupt devmap FTS5 index")
	}
	if !report.DevmapSearchIndexDamaged {
		t.Fatalf("expected DevmapSearchIndexDamaged=true")
	}
	found := false
	for _, p := range report.Problems {
		if strings.Contains(p, "devmap search index") && strings.Contains(p, "devmap repair --fts") {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("expected FTS5 corruption problem in Problems, got %v", report.Problems)
	}

	code := runDoctor([]string{"--json", "--project-root", root})
	if code != 1 {
		t.Fatalf("runDoctor exit code = %d, want 1", code)
	}
}

func TestDoctorFailsOnClaudeLocalScopeDuplicateBesidePlugin(t *testing.T) {
	t.Setenv("DEVMAP_BIN", testsupport.Devmap(t))
	home := t.TempDir()
	root := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("CLAUDE_CONFIG_DIR", "")

	// Set up an enabled Dev Map plugin in ~/.claude.
	pluginDir := filepath.Join(home, ".claude", "plugins", "cache", "devmap-local", "devmap", "1.0.0")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(
		filepath.Join(pluginDir, ".mcp.json"),
		[]byte(`{"mcpServers":{"devmap":{"command":"/opt/plugin/devmap","args":["mcp"]}}}`),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	installedPlugins := `{"plugins":{"devmap@devmap-local":[{"installPath":` + mustJSONString(t, pluginDir) + `}]}}`
	if err := os.WriteFile(
		filepath.Join(home, ".claude", "plugins", "installed_plugins.json"),
		[]byte(installedPlugins),
		0o644,
	); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(
		filepath.Join(home, ".claude", "settings.json"),
		[]byte(`{"enabledPlugins":{"devmap@devmap-local":true}}`),
		0o644,
	); err != nil {
		t.Fatal(err)
	}

	// Register a local-scope devmap entry for this repo in ~/.claude.json (no top-level mcpServers).
	claudeJSON := `{"projects":{` + mustJSONString(t, root) + `:{"mcpServers":{"devmap":{"command":"/opt/local/devmap","args":["mcp"]}}}}}`
	if err := os.WriteFile(filepath.Join(home, ".claude.json"), []byte(claudeJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	code, jsonOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root, "--json"})
	})
	if code != 1 {
		t.Fatalf("runDoctor exit code = %d, want 1; output:\n%s", code, jsonOut)
	}

	var rep doctorReport
	if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
		t.Fatalf("doctor --json output is not valid JSON (%v):\n%s", err, jsonOut)
	}
	if rep.OK {
		t.Fatalf("expected ok=false when local-scope duplicate exists beside plugin: %+v", rep)
	}
	if rep.HostConfig == nil || rep.HostConfig.DuplicateMCPRegistrationWarning == "" {
		t.Fatalf("expected non-empty duplicate_mcp_registration_warning, got host_config=%+v", rep.HostConfig)
	}
	if !strings.Contains(rep.HostConfig.DuplicateMCPRegistrationWarning, "[project: "+root+"]") {
		t.Errorf("duplicate_mcp_registration_warning = %q, want mention of [project: %s]", rep.HostConfig.DuplicateMCPRegistrationWarning, root)
	}
	var foundProblem bool
	for _, p := range rep.Problems {
		if strings.HasPrefix(p, "duplicate mcp:") {
			foundProblem = true
			break
		}
	}
	if !foundProblem {
		t.Errorf("expected duplicate mcp problem in Problems, got: %v", rep.Problems)
	}
}

func mustJSONString(t *testing.T, s string) string {
	t.Helper()
	b, err := json.Marshal(s)
	if err != nil {
		t.Fatal(err)
	}
	return string(b)
}
