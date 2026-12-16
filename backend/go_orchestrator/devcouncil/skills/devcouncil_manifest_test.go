package skills_test

import (
	"fmt"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/skills"
)

func TestDevcouncilSkillMatchesCanonicalToolSpecs(t *testing.T) {
	all, err := skills.Embedded.Load()
	if err != nil {
		t.Fatal(err)
	}
	var content string
	for _, s := range all {
		if s.Name == "devcouncil" {
			content = string(s.Content)
			break
		}
	}
	if content == "" {
		t.Fatal("devcouncil skill missing from embedded library")
	}

	specs := dc.SharedToolSpecs()
	wantCount := fmt.Sprintf("(%d) tools", len(specs))
	if !strings.Contains(content, wantCount) {
		t.Fatalf("devcouncil.md does not report %q matching dc.SharedToolSpecs() (len=%d)", wantCount, len(specs))
	}
	if strings.Contains(content, "exactly eight tools") {
		t.Fatalf("devcouncil.md still claims eight tools instead of %d", len(specs))
	}
	for _, spec := range specs {
		needle := "`" + spec.Name + "`"
		if !strings.Contains(content, needle) {
			t.Errorf("devcouncil.md is missing canonical tool %s from dc/toolspecs.go", needle)
		}
	}
}
