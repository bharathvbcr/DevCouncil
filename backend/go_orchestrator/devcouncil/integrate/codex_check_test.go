package integrate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// stagedDevmapForTest copies testsupport's devmap binary to a non-symlinked
// path outside target/devcouncil-testbin under the test's isolated HOME.
// CheckCodexRegistration invokes `devmap integrate codex --scope project
// --check` without `--binary`, and devmap rightly refuses to register a hashed
// test binary under target/devcouncil-testbin in `.codex-plugin/.mcp.json`.
func stagedDevmapForTest(t *testing.T) string {
	t.Helper()
	builtBin := testsupport.Devmap(t)
	home := testsupport.IsolateHostConfig(t).Home
	installedDir := filepath.Join(home, ".local", "bin")
	if err := os.MkdirAll(installedDir, 0o755); err != nil {
		t.Fatalf("mkdir installed bin: %v", err)
	}
	staged := filepath.Join(installedDir, testsupport.ExecutableName("devmap"))
	raw, err := os.ReadFile(builtBin)
	if err != nil {
		t.Fatalf("read built devmap: %v", err)
	}
	if err := os.WriteFile(staged, raw, 0o755); err != nil {
		t.Fatalf("stage devmap: %v", err)
	}
	return staged
}

func writeCodexConfig(t *testing.T, root, content string) string {
	t.Helper()
	p := filepath.Join(root, ".codex", "config.toml")
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		t.Fatalf("mkdir .codex: %v", err)
	}
	if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", p, err)
	}
	return p
}

func TestCheckCodexRegistrationSkipsUnintegratedRepoWithoutInvokingDevmap(t *testing.T) {
	missingDevmap := filepath.Join(t.TempDir(), "nonexistent-devmap")

	cases := []struct {
		name   string
		config string // empty means no .codex/config.toml
	}{
		{
			name:   "no_config_no_receipt",
			config: "",
		},
		{
			name:   "valid_user_config",
			config: "model = \"o5\"\n",
		},
		{
			name:   "inline_table_mcp_servers",
			config: "mcp_servers = { other = { command = \"foo\" } }\n",
		},
		{
			name:   "non_table_mcp_servers",
			config: "mcp_servers = \"not-a-table\"\n",
		},
		{
			name:   "invalid_toml",
			config: "this is = = not toml\n",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := newRepo(t)
			var cfgPath string
			if tc.config != "" {
				cfgPath = writeCodexConfig(t, root, tc.config)
			}

			problems := CheckCodexRegistration(root, fakeSelf, missingDevmap)
			if len(problems) != 0 {
				t.Fatalf("CheckCodexRegistration returned problems for unintegrated repo: %v", problems)
			}

			if cfgPath != "" {
				got, err := os.ReadFile(cfgPath)
				if err != nil {
					t.Fatalf("read %s: %v", cfgPath, err)
				}
				if string(got) != tc.config {
					t.Fatalf("CheckCodexRegistration modified %s", cfgPath)
				}
			}
		})
	}
}

func TestCheckCodexRegistrationChecksDevCouncilEntryWithoutReceipt(t *testing.T) {
	t.Run("missing_devmap_reports_error", func(t *testing.T) {
		root := newRepo(t)
		writeCodexConfig(t, root, "[mcp_servers.devcouncil]\ncommand = \"/old/devcouncil\"\nargs = [\"mcp\"]\n")
		missingDevmap := filepath.Join(t.TempDir(), "nonexistent-devmap")

		problems := CheckCodexRegistration(root, fakeSelf, missingDevmap)
		if len(problems) == 0 || !strings.Contains(strings.Join(problems, "\n"), "cannot check .codex/config.toml") {
			t.Fatalf("expected missing devmap problem, got: %v", problems)
		}
	})

	bin := stagedDevmapForTest(t)

	t.Run("drifted_entry_without_receipt", func(t *testing.T) {
		root := newRepo(t)
		writeCodexConfig(t, root, "[mcp_servers.devcouncil]\ncommand = \"/old/devcouncil\"\nargs = [\"mcp\"]\n")

		problems := CheckCodexRegistration(root, fakeSelf, bin)
		if len(problems) == 0 || !strings.Contains(strings.Join(problems, "\n"), "drifted") {
			t.Fatalf("expected drift problem for devcouncil entry without receipt, got: %v", problems)
		}
	})

	t.Run("inline_table_with_devcouncil_without_receipt", func(t *testing.T) {
		root := newRepo(t)
		writeCodexConfig(t, root, "mcp_servers = { devcouncil = { command = \"/old/devcouncil\", args = [\"mcp\"] } }\n")

		problems := CheckCodexRegistration(root, fakeSelf, bin)
		if len(problems) == 0 || !strings.Contains(strings.Join(problems, "\n"), "edit it by hand") {
			t.Fatalf("expected layout refusal for inline-table devcouncil entry, got: %v", problems)
		}
	})
}

func TestCheckCodexRegistrationChecksWhenReceiptPresentEvenWithoutMention(t *testing.T) {
	bin := stagedDevmapForTest(t)
	root := newRepo(t)
	apply(t, bin, root, "codex")

	// Overwriting .codex/config.toml without any devcouncil mention must still report drift when a receipt exists.
	cfgPath := writeCodexConfig(t, root, "model = \"o5\"\n")
	problems := CheckCodexRegistration(root, fakeSelf, bin)
	if len(problems) == 0 || !strings.Contains(strings.Join(problems, "\n"), "drifted") {
		t.Fatalf("expected drift problem when receipt exists and devcouncil entry was removed, got: %v", problems)
	}

	// Removing .codex/config.toml altogether must also still report drift when a receipt exists.
	if err := os.Remove(cfgPath); err != nil {
		t.Fatalf("remove %s: %v", cfgPath, err)
	}
	problems = CheckCodexRegistration(root, fakeSelf, bin)
	if len(problems) == 0 || !strings.Contains(strings.Join(problems, "\n"), "drifted") {
		t.Fatalf("expected drift problem when receipt exists and config is missing, got: %v", problems)
	}
}
