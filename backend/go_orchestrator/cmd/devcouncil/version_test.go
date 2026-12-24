package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version"
)

func TestVersionCommandPrintsTheProductVersion(t *testing.T) {
	for _, flag := range []string{"--version", "-V", "-v", "version"} {
		stdout, restore := swapStdout(t)
		code := dispatch([]string{flag})
		restore()
		if code != 0 {
			t.Fatalf("%s exit %d, want 0", flag, code)
		}
		got := strings.TrimSpace(stdout.String())
		want := "devcouncil " + Version + " (build " + version.BuildID() + ")"
		if got != want {
			t.Fatalf("%s stdout = %q, want %q", flag, got, want)
		}
	}
}

func TestVersionCommandJSONOutput(t *testing.T) {
	cases := [][]string{
		{"version", "--json"},
		{"--version", "--json"},
		{"-V", "--json"},
		{"-v", "--json"},
		{"--json", "version"},
		{"--json", "--version"},
	}
	for _, args := range cases {
		stdout, restore := swapStdout(t)
		code := dispatch(args)
		restore()
		if code != 0 {
			t.Fatalf("%v exit %d, want 0", args, code)
		}
		var payload struct {
			OK              bool   `json:"ok"`
			ID              string `json:"id"`
			Component       string `json:"component"`
			Version         string `json:"version"`
			BuildID         string `json:"build_id"`
			ProtocolVersion int    `json:"protocol_version"`
		}
		if err := json.Unmarshal([]byte(strings.TrimSpace(stdout.String())), &payload); err != nil {
			t.Fatalf("%v returned non-JSON: %v (%s)", args, err, stdout.String())
		}
		if !payload.OK || payload.ID != "host" || payload.Component != "devcouncil" || payload.Version != Version || payload.ProtocolVersion != ProtocolVersion {
			t.Fatalf("%v returned unexpected payload: %+v", args, payload)
		}
		if payload.BuildID == "" || payload.BuildID != version.BuildID() {
			t.Fatalf("%v build_id = %q, want %q", args, payload.BuildID, version.BuildID())
		}
	}
}

func TestVersionAgreesWithNpmAndRustWorkspace(t *testing.T) {
	root := repoRoot(t)
	npm := npmVersion(t, filepath.Join(root, "package.json"))
	if npm != Version {
		t.Fatalf("package.json version %q, Go Version %q", npm, Version)
	}
	lock := npmVersion(t, filepath.Join(root, "package-lock.json"))
	if lock != Version {
		t.Fatalf("package-lock.json version %q, Go Version %q", lock, Version)
	}
	rust := rustWorkspaceVersion(t, filepath.Join(root, "rust", "Cargo.toml"))
	if rust != Version {
		t.Fatalf("rust/Cargo.toml workspace.package.version %q, Go Version %q", rust, Version)
	}
}

func TestProductVersionHasReleaseNotes(t *testing.T) {
	root := repoRoot(t)
	notes := filepath.Join(root, "docs", "releases", "v"+Version+".md")
	raw, err := os.ReadFile(notes)
	if err != nil {
		t.Fatalf("GitHub Release notes missing for %s: %v", Version, err)
	}
	text := string(raw)
	if strings.TrimSpace(text) == "" {
		t.Fatalf("release notes are empty: %s", notes)
	}
	if !strings.Contains(text, Version) {
		t.Fatalf("release notes do not mention %s: %s", Version, notes)
	}
}

func repoRoot(t *testing.T) string {
	t.Helper()
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	root := filepath.Clean(filepath.Join(filepath.Dir(file), "..", "..", "..", ".."))
	if _, err := os.Stat(filepath.Join(root, "package.json")); err != nil {
		t.Fatalf("repo root does not contain package.json: %s (%v)", root, err)
	}
	return root
}

func npmVersion(t *testing.T, path string) string {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var payload struct {
		Version string `json:"version"`
	}
	if err := json.Unmarshal(raw, &payload); err != nil {
		t.Fatal(err)
	}
	if payload.Version == "" {
		t.Fatalf("%s has an empty version", path)
	}
	return payload.Version
}

func rustWorkspaceVersion(t *testing.T, path string) string {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	section := ""
	for _, line := range strings.Split(string(raw), "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") {
			section = trimmed
			continue
		}
		if section != "[workspace.package]" {
			continue
		}
		if !strings.HasPrefix(trimmed, "version") {
			continue
		}
		_, value, ok := strings.Cut(trimmed, "=")
		if !ok {
			continue
		}
		return strings.Trim(strings.TrimSpace(value), `"`)
	}
	t.Fatalf("%s has no [workspace.package] version", path)
	return ""
}
