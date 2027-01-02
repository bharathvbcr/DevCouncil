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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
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
  "duplicate_mcp_registration_warning": "warp loads duplicate devmap",
  "skills_receipt_warning": "1 installed DevMap skill file(s) are missing or differ; run devmap skills install",
  "plugin_warning": "/home/user/.claude/plugins/cache/devmap-local/devmap/0.0.1: installed plugin version 0.0.1 does not match binary"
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
	if !strings.Contains(rep.HostConfig.SkillsReceiptWarning, "installed DevMap skill file(s)") {
		t.Errorf("skills_receipt_warning = %q", rep.HostConfig.SkillsReceiptWarning)
	}
	if !strings.Contains(rep.HostConfig.PluginWarning, "installed plugin version 0.0.1") {
		t.Errorf("plugin_warning = %q", rep.HostConfig.PluginWarning)
	}
	if len(rep.HostWarnings) != 6 {
		t.Errorf("len(host_warnings) = %d, want 6: %v", len(rep.HostWarnings), rep.HostWarnings)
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
		"host warning: skills receipt:",
		"host warning: plugin:",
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

func TestDoctorInspectsDevmapStoreInDotDevmapAndDevmapHome(t *testing.T) {
	t.Run("dot_devmap", func(t *testing.T) {
		t.Setenv("DEVMAP_HOME", "")
		root := t.TempDir()
		binDir := t.TempDir()
		dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
			t.Fatal(err)
		}
		fakeBin := writeFakeDevmapDoctor(
			t,
			binDir,
			`echo '{"search_index_damaged":true,"search_index_warning":"nodes_fts corrupt; run devmap repair --fts","diagnostics":[{"code":"search_index","severity":"error","category":"store","message":"nodes_fts corrupt; run devmap repair --fts","remedy":"devmap repair --fts"}]}'`,
		)
		t.Setenv("DEVMAP_BIN", fakeBin)

		code, jsonOut := captureStdout(t, func() int {
			return runDoctor([]string{"--json", "--project-root", root})
		})
		if code != 1 {
			t.Fatalf("exit code = %d, want 1", code)
		}
		var rep doctorReport
		if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
			t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
		}
		if rep.DevmapDB != dbPath {
			t.Fatalf("DevmapDB = %q, want %q", rep.DevmapDB, dbPath)
		}
		if !rep.DevmapSearchIndexDamaged {
			t.Fatalf("expected DevmapSearchIndexDamaged=true for .devmap store")
		}
		found := false
		for _, p := range rep.Problems {
			if strings.Contains(p, "devmap search index:") {
				found = true
			}
		}
		if !found {
			t.Fatalf("expected devmap search index problem, got %v", rep.Problems)
		}
	})

	t.Run("devmap_home", func(t *testing.T) {
		root := t.TempDir()
		devmapHome := t.TempDir()
		t.Setenv("DEVMAP_HOME", devmapHome)
		binDir := t.TempDir()
		dbPath := filepath.Join(repomap.ScopedHomeStateDir(devmapHome, root), "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
			t.Fatal(err)
		}
		fakeBin := writeFakeDevmapDoctor(
			t,
			binDir,
			`echo '{"missing_indexes":["idx_edges_src"],"store_index_warning":"missing declared index idx_edges_src; run devmap build","search_index_damaged":null,"search_index_warning":null,"diagnostics":[{"code":"store_index","severity":"error","category":"store","message":"missing declared index idx_edges_src; run devmap build","remedy":"devmap build"}]}'`,
		)
		t.Setenv("DEVMAP_BIN", fakeBin)

		code, jsonOut := captureStdout(t, func() int {
			return runDoctor([]string{"--json", "--project-root", root})
		})
		if code != 1 {
			t.Fatalf("exit code = %d, want 1", code)
		}
		var rep doctorReport
		if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
			t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
		}
		if rep.DevmapDB != dbPath {
			t.Fatalf("DevmapDB = %q, want %q", rep.DevmapDB, dbPath)
		}
		if rep.DevmapSearchIndexDamaged {
			t.Fatalf("expected DevmapSearchIndexDamaged=false for missing declared index")
		}
		var sawStoreIndex, sawSearchIndex bool
		for _, p := range rep.Problems {
			if strings.Contains(p, "devmap store index:") {
				sawStoreIndex = true
			}
			if strings.Contains(p, "devmap search index:") {
				sawSearchIndex = true
			}
		}
		if !sawStoreIndex || sawSearchIndex {
			t.Fatalf("problems = %v; want devmap store index without devmap search index", rep.Problems)
		}
	})
}

func TestDoctorReportsMissingDeclaredIndexesUnderStoreIndexNotSearchIndex(t *testing.T) {
	// Test both modern devmap (search_index_warning=null) and legacy devmap
	// (which also copied the unreadable reason into search_index_warning).
	cases := []struct {
		name    string
		payload string
	}{
		{
			name:    "canonical",
			payload: `{"missing_indexes":["idx_unresolved_rows_callee"],"store_index_warning":"missing declared index idx_unresolved_rows_callee; rebuild with devmap build","search_index_damaged":null,"search_index_warning":null,"diagnostics":[{"code":"store_index","severity":"error","category":"store","message":"missing declared index idx_unresolved_rows_callee; rebuild with devmap build","remedy":"devmap build"}]}`,
		},
		{
			name:    "legacy_dual_warning",
			payload: `{"missing_indexes":["idx_unresolved_rows_callee"],"store_index_warning":"missing declared index idx_unresolved_rows_callee; rebuild with devmap build","search_index_damaged":null,"search_index_warning":"store unreadable: missing declared index idx_unresolved_rows_callee"}`,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("DEVMAP_HOME", "")
			root := t.TempDir()
			binDir := t.TempDir()
			dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
			if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
				t.Fatal(err)
			}
			fakeBin := writeFakeDevmapDoctor(t, binDir, "cat <<'EOF'\n"+tc.payload+"\nEOF")
			t.Setenv("DEVMAP_BIN", fakeBin)

			code, jsonOut := captureStdout(t, func() int {
				return runDoctor([]string{"--json", "--project-root", root})
			})
			if code != 1 {
				t.Fatalf("exit code = %d, want 1", code)
			}
			var rep doctorReport
			if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
				t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
			}
			if rep.DevmapSearchIndexDamaged {
				t.Fatalf("devmap_search_index_damaged must be false for missing declared B-tree index")
			}
			var hasStoreIndex, hasSearchIndex bool
			for _, p := range rep.Problems {
				if strings.Contains(p, "devmap store index:") && strings.Contains(p, "idx_unresolved_rows_callee") {
					hasStoreIndex = true
				}
				if strings.Contains(p, "devmap search index:") {
					hasSearchIndex = true
				}
			}
			if !hasStoreIndex {
				t.Fatalf("expected devmap store index problem, got %v", rep.Problems)
			}
			if hasSearchIndex {
				t.Fatalf("must not report devmap search index problem for missing declared index: %v", rep.Problems)
			}

			_, textOut := captureStdout(t, func() int {
				return runDoctor([]string{"--project-root", root})
			})
			if !strings.Contains(textOut, "devmap store index:") {
				t.Fatalf("text output missing 'devmap store index:':\n%s", textOut)
			}
			if strings.Contains(textOut, "devmap search index:") {
				t.Fatalf("text output must not contain 'devmap search index:':\n%s", textOut)
			}
		})
	}
}

func TestDoctorMCPInvokesDevmapDoctorAtMostOnce(t *testing.T) {
	t.Setenv("DEVMAP_HOME", "")
	root := t.TempDir()
	binDir := t.TempDir()
	countFile := filepath.Join(binDir, "doctor-count.txt")
	envFile := filepath.Join(binDir, "autospawn.txt")

	// Create a .devmap store so store inspection is active too.
	dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(dbPath, []byte("placeholder"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Fake devmap counts every `doctor` invocation and records DEVMAP_AUTOSPAWN.
	// For `mcp` invocations it exits immediately (not a doctor call).
	fakeDevmap := writeExecutableScript(t, binDir, "devmap", `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "doctor" ]; then
    printf '1\n' >> "`+countFile+`"
    printf '%s' "$DEVMAP_AUTOSPAWN" > "`+envFile+`"
    cat <<'EOF'
{
  "search_index_damaged": false,
  "search_index_warning": null,
  "missing_indexes": [],
  "store_index_warning": null,
  "diagnostics": [],
  "build": {"id": "testbuild"},
  "host_mcp_binaries": {
    "devmap": [{"path": "/nonexistent/devmap-mcp", "source": "test", "exists": false}],
    "devcouncil": [{"path": "/nonexistent/devcouncil-mcp", "source": "test", "exists": false}]
  },
  "binaries": []
}
EOF
    exit 0
  fi
done
exit 1
`)
	t.Setenv("DEVMAP_BIN", fakeDevmap)

	_, _ = captureStdout(t, func() int {
		return runDoctor([]string{"--json", "--mcp", "--project-root", root})
	})

	rawCount, err := os.ReadFile(countFile)
	if err != nil {
		t.Fatalf("expected devmap doctor to be called once, read count: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(rawCount)), "\n")
	if len(lines) != 1 {
		t.Fatalf("devmap doctor invoked %d times under --mcp, want 1", len(lines))
	}
	rawEnv, err := os.ReadFile(envFile)
	if err != nil {
		t.Fatalf("read DEVMAP_AUTOSPAWN file: %v", err)
	}
	if string(rawEnv) != "0" {
		t.Fatalf("DEVMAP_AUTOSPAWN = %q, want \"0\"", string(rawEnv))
	}
}

func TestDoctorLegacyFallbackSurfacesAllWarningsGitFreshnessAndIgnoresCleanupNote(t *testing.T) {
	t.Setenv("DEVMAP_HOME", "")
	root := t.TempDir()
	binDir := t.TempDir()
	fakeDevmap := writeExecutableScript(t, binDir, "devmap", `#!/bin/sh
cat <<'EOF'
{
  "stale_server_warning": "stale devmap mcp daemon running",
  "plugin_cleanup_note": "leftover cache version 0.0.1; safe to delete",
  "git": {"warning": "git 2.38.0 does not honour GIT_NO_LAZY_FETCH", "error": null},
  "freshness": {
    "repo_map": {"stale": true, "reason": "head changed since repo_map.json was written"},
    "stacked_lane": {"error": "stacked worktree lease points to missing base snapshot"}
  }
}
EOF
`)
	t.Setenv("DEVMAP_BIN", fakeDevmap)

	_, jsonOut := captureStdout(t, func() int {
		return runDoctor([]string{"--json", "--project-root", root})
	})
	var rep doctorReport
	if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
		t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
	}
	joinedWarnings := strings.Join(rep.Warnings, "\n")
	for _, want := range []string{
		"stale devmap mcp daemon running",
		"git 2.38.0 does not honour GIT_NO_LAZY_FETCH",
		"head changed since repo_map.json was written",
		"stacked worktree lease points to missing base snapshot",
	} {
		if !strings.Contains(joinedWarnings, want) {
			t.Errorf("JSON warnings missing %q:\n%s", want, joinedWarnings)
		}
	}
	if strings.Contains(joinedWarnings, "leftover cache version") {
		t.Errorf("plugin_cleanup_note must not appear in warnings:\n%s", joinedWarnings)
	}

	_, textOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root})
	})
	for _, want := range []string{
		"stale devmap mcp daemon running",
		"git 2.38.0 does not honour GIT_NO_LAZY_FETCH",
		"head changed since repo_map.json was written",
		"stacked worktree lease points to missing base snapshot",
	} {
		if !strings.Contains(textOut, want) {
			t.Errorf("text output missing %q:\n%s", want, textOut)
		}
	}
	if strings.Contains(textOut, "leftover cache version") {
		t.Errorf("plugin_cleanup_note must not appear in text output:\n%s", textOut)
	}
}

func TestDoctorSurfacesMissingDevcouncilHostBinaries(t *testing.T) {
	root := t.TempDir()
	binDir := t.TempDir()
	fakeDevmap := writeExecutableScript(t, binDir, "devmap", `#!/bin/sh
cat <<'EOF'
{
  "host_mcp_binaries": {
    "devcouncil": [
      {
        "path": "/usr/local/bin/devcouncil",
        "source": "~/.claude.json",
        "exists": true
      },
      {
        "path": "/tmp/devcouncil-bootstrap-123/dcinstall",
        "source": "~/.cursor/mcp.json,.mcp.json",
        "exists": false
      }
    ]
  }
}
EOF
`)
	t.Setenv("DEVMAP_BIN", fakeDevmap)

	_, jsonOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root, "--json"})
	})
	var rep doctorReport
	if err := json.Unmarshal([]byte(jsonOut), &rep); err != nil {
		t.Fatalf("invalid JSON (%v):\n%s", err, jsonOut)
	}
	if len(rep.HostWarnings) != 1 {
		t.Fatalf("len(host_warnings) = %d, want 1: %v", len(rep.HostWarnings), rep.HostWarnings)
	}
	w := rep.HostWarnings[0]
	for _, want := range []string{
		"/tmp/devcouncil-bootstrap-123/dcinstall",
		"~/.cursor/mcp.json,.mcp.json",
		"devcouncil integrate <host> --apply",
	} {
		if !strings.Contains(w, want) {
			t.Errorf("host warning %q missing %q", w, want)
		}
	}
	if strings.Contains(w, "/usr/local/bin/devcouncil") {
		t.Errorf("existing devcouncil binary unexpectedly warned: %q", w)
	}

	_, textOut := captureStdout(t, func() int {
		return runDoctor([]string{"--project-root", root})
	})
	if !strings.Contains(textOut, "host warning: missing devcouncil binary: /tmp/devcouncil-bootstrap-123/dcinstall (~/.cursor/mcp.json,.mcp.json); run `devcouncil integrate <host> --apply`") {
		t.Errorf("text output missing missing-devcouncil host warning:\n%s", textOut)
	}
}
