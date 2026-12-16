package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestGeneratedDocsCoverLiveGoCommandsAndMCPTools(t *testing.T) {
	repoRoot := filepath.Join("..", "..", "..", "..")
	cliRefRaw, err := os.ReadFile(filepath.Join(repoRoot, "docs", "cli-reference.md"))
	if err != nil {
		t.Fatalf("read docs/cli-reference.md: %v", err)
	}
	cliRef := string(cliRefRaw)

	heroLoopRaw, err := os.ReadFile(filepath.Join(repoRoot, "docs", "hero-loop.md"))
	if err != nil {
		t.Fatalf("read docs/hero-loop.md: %v", err)
	}
	heroLoop := string(heroLoopRaw)

	for name := range commands {
		if strings.HasPrefix(name, "-") {
			continue
		}
		want := "`devcouncil " + name + "`"
		if !strings.Contains(cliRef, want) {
			t.Errorf("docs/cli-reference.md missing live Go command %s (run `npm run gen:docs`)", want)
		}
	}

	for _, spec := range dc.SharedToolSpecs() {
		want := "`" + spec.Name + "`"
		if !strings.Contains(cliRef, want) {
			t.Errorf("docs/cli-reference.md missing live Go MCP tool %s (run `npm run gen:docs`)", want)
		}
		if !strings.Contains(heroLoop, want) {
			t.Errorf("docs/hero-loop.md missing live Go MCP tool %s (run `npm run gen:docs`)", want)
		}
	}
}
