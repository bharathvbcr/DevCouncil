package policy

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestFileGateOrgForbiddenChanges_HardEvenWithoutTask(t *testing.T) {
	root := t.TempDir()
	g := FileGate{
		Root:                root,
		HardRules:           true,
		OrgForbiddenChanges: []string{"infra/prod/**", "deploy/"},
	}

	for _, path := range []string{
		"infra/prod/main.tf",
		"INFRA/PROD/MAIN.TF",
		"infra/../infra/prod/main.tf",
		"deploy/release.yaml",
		"deploy",
	} {
		d := g.EvaluateFileChange(path, nil, dc.OpModify, false)
		if !d.Blocked() || d.Action != Deny || d.Severity != Hard || d.Rule != RuleOrgForbiddenChange {
			t.Errorf("EvaluateFileChange(%q, nil) = %+v; want hard %s denial", path, d, RuleOrgForbiddenChange)
		}
		if !strings.Contains(strings.ToLower(d.Reason), "enterprise policy") {
			t.Errorf("EvaluateFileChange(%q, nil) reason = %q; want enterprise policy mention", path, d.Reason)
		}
	}

	// Non-forbidden path with task == nil falls through to soft RuleNoTask.
	d := g.EvaluateFileChange("src/app.ts", nil, dc.OpModify, false)
	if !d.Blocked() || d.Rule != RuleNoTask || d.Severity != Soft {
		t.Errorf("non-forbidden path with task=nil = %+v; want soft %s", d, RuleNoTask)
	}
}

func TestFileGateOrgForbiddenChanges_OverridesTaskPlannedFiles(t *testing.T) {
	root := t.TempDir()
	g := FileGate{
		Root:                root,
		HardRules:           true,
		OrgForbiddenChanges: []string{"infra/prod/**"},
	}
	task := &dc.Task{
		ID: "TASK-1",
		PlannedFiles: []dc.PlannedFile{
			{Path: "infra/prod/**", AllowedChange: dc.ChangeModify},
			{Path: "src/**", AllowedChange: dc.ChangeModify},
		},
	}

	d := g.EvaluateFileChange("infra/prod/main.tf", task, dc.OpModify, false)
	if !d.Blocked() || d.Severity != Hard || d.Rule != RuleOrgForbiddenChange {
		t.Fatalf("org forbidden path with planned task = %+v; want hard %s", d, RuleOrgForbiddenChange)
	}
	if d.TaskID != "TASK-1" {
		t.Errorf("TaskID = %q, want TASK-1", d.TaskID)
	}

	// Planned non-forbidden path remains allowed.
	ok := g.EvaluateFileChange("src/app.ts", task, dc.OpModify, false)
	if ok.Blocked() || ok.Action != Allow {
		t.Errorf("planned non-forbidden path = %+v; want allow", ok)
	}
}

func TestFileGateOrgForbiddenChanges_PreservesAliasCheck(t *testing.T) {
	root := t.TempDir()
	realPath := filepath.Join(root, "locked.yaml")
	aliasPath := filepath.Join(root, "alias.yaml")
	if err := os.WriteFile(realPath, []byte("prod: true\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(realPath, aliasPath); err != nil {
		t.Skipf("hard link unsupported on this filesystem: %v", err)
	}

	g := FileGate{
		Root:                root,
		HardRules:           true,
		OrgForbiddenChanges: []string{"locked.yaml"},
	}
	d := g.EvaluateFileChange("alias.yaml", nil, dc.OpModify, false)
	if !d.Blocked() || d.Severity != Hard || d.Rule != RuleOrgForbiddenChange {
		t.Fatalf("hard-link alias of org-forbidden file = %+v; want hard %s", d, RuleOrgForbiddenChange)
	}
	if !strings.Contains(d.Reason, "locked.yaml") {
		t.Errorf("alias reason = %q; want mention of locked.yaml", d.Reason)
	}
}

func TestFileGateWithoutOrgForbiddenChanges_Unchanged(t *testing.T) {
	root := t.TempDir()
	g := FileGate{
		Root:      root,
		HardRules: true,
	}
	d := g.EvaluateFileChange("infra/prod/main.tf", nil, dc.OpModify, false)
	if d.Rule != RuleNoTask || d.Severity != Soft {
		t.Errorf("without OrgForbiddenChanges, got %+v; want soft %s", d, RuleNoTask)
	}
}

func TestOrgPolicyHasForbiddenChangesAndClone(t *testing.T) {
	if (OrgPolicy{}).HasForbiddenChanges() {
		t.Error("zero-value OrgPolicy should report HasForbiddenChanges() == false")
	}
	if (OrgPolicy{ForbiddenChanges: []string{"", "   "}}).HasForbiddenChanges() {
		t.Error("blank-only OrgPolicy should report HasForbiddenChanges() == false")
	}
	if !(OrgPolicy{ForbiddenChanges: []string{"./"}}).HasForbiddenChanges() {
		t.Error("root './' pattern should report HasForbiddenChanges() == true")
	}

	orig := OrgPolicy{ForbiddenChanges: []string{"org_secret/**"}}
	if !orig.HasForbiddenChanges() {
		t.Error("non-empty OrgPolicy should report HasForbiddenChanges() == true")
	}
	cp := orig.Clone()
	orig.ForbiddenChanges[0] = "mutated/**"
	if len(cp.ForbiddenChanges) != 1 || cp.ForbiddenChanges[0] != "org_secret/**" {
		t.Errorf("Clone did not isolate backing slice: got %v", cp.ForbiddenChanges)
	}
}
