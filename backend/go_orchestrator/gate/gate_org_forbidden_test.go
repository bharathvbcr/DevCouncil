package gate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestGateOrgForbiddenWrite(t *testing.T) {
	task := &dc.Task{
		ID: "TASK-ORG-1",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "src/calc.go", AllowedChange: dc.ChangeModify},
		},
	}

	// Strict mode: enterprise forbidden_changes overrides task PlannedFiles.
	g := newGate(t, nil)
	g.OrgForbiddenChanges = []string{"org_secret/**"}

	d, err := g.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("EvaluateWrite(org_secret/policy.txt): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("EvaluateWrite(org_secret/policy.txt) = %+v; want hard %s denial", d, policy.RuleOrgForbiddenChange)
	}
	if !strings.Contains(strings.ToLower(d.Reason), "enterprise policy") {
		t.Errorf("EvaluateWrite reason = %q; want enterprise policy mention", d.Reason)
	}

	// Hard org.forbidden_change denial cannot be cleared by a grant.
	if _, err := g.RequestOverride(d, grants.Grantor{Authority: grants.Human, ID: "operator"}, "override attempt", ""); err == nil {
		t.Fatal("RequestOverride succeeded on hard org.forbidden_change denial; want error")
	}

	// Control: allowed non-forbidden planned path stays cleanly allowed.
	ok, err := g.EvaluateWrite("src/calc.go", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("EvaluateWrite(src/calc.go): %v", err)
	}
	if !ok.Clean() {
		t.Errorf("EvaluateWrite(src/calc.go) = %+v; want clean allow", ok)
	}

	// Advisory mode cannot demote a hard org.forbidden_change denial.
	advisory := newGate(t, map[string]string{flags.PolicyFileMode: flags.ModeAdvisory})
	advisory.OrgForbiddenChanges = []string{"org_secret/**"}
	advDec, err := advisory.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("advisory EvaluateWrite(org_secret/policy.txt): %v", err)
	}
	if !advDec.Blocked() || advDec.Severity != policy.Hard || advDec.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("advisory EvaluateWrite(org_secret/policy.txt) = %+v; want hard %s denial", advDec, policy.RuleOrgForbiddenChange)
	}
}

func TestGateOrgForbiddenCommandRedirect(t *testing.T) {
	task := &dc.Task{
		ID: "TASK-ORG-2",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "src/calc.go", AllowedChange: dc.ChangeModify},
		},
		AllowedCommands: []string{"echo *"},
	}

	g := newGate(t, nil)
	g.OrgForbiddenChanges = []string{"org_secret/**"}

	d, err := g.EvaluateCommand("echo x > org_secret/policy.txt", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(redirect to forbidden): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("EvaluateCommand(echo x > org_secret/policy.txt) = %+v; want hard %s denial", d, policy.RuleOrgForbiddenChange)
	}

	// Control: redirect to allowed non-forbidden path stays allowed.
	ok, err := g.EvaluateCommand("echo x > src/calc.go", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(redirect to allowed): %v", err)
	}
	if !ok.Clean() {
		t.Errorf("EvaluateCommand(echo x > src/calc.go) = %+v; want clean allow", ok)
	}
}

func TestGateOrgForbiddenSiblingWorktreeWrite(t *testing.T) {
	mainRoot, _, _ := setupGateWorktreeEnv(t)
	g := newGateAtRoot(t, mainRoot, nil)
	g.OrgForbiddenChanges = []string{"org_secret/**"}

	task := &dc.Task{
		ID: "TASK-ORG-3",
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/calc.go", AllowedChange: dc.ChangeModify},
		},
		AllowedCommands: []string{"git *"},
	}

	for _, cmd := range []string{
		"git -C ../wt-b checkout -- org_secret/policy.txt",
		"git -C ../wt-b rm org_secret/policy.txt",
	} {
		d, err := g.EvaluateCommand(cmd, task)
		if err != nil {
			t.Fatalf("EvaluateCommand(%q): %v", cmd, err)
		}
		if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
			t.Errorf("EvaluateCommand(%q) = %+v; want hard %s denial", cmd, d, policy.RuleOrgForbiddenChange)
		}
	}
}

func TestGateOrgForbiddenUnjudgedWriterWithoutTask(t *testing.T) {
	g := newGate(t, nil)
	g.GlobalAllowedCommands = []string{"git *"}
	g.OrgForbiddenChanges = []string{"org_secret/**"}

	d, err := g.EvaluateCommand("git apply patch.diff", nil)
	if err != nil {
		t.Fatalf("EvaluateCommand(git apply patch.diff, nil): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleCommandSubstitution {
		t.Fatalf("EvaluateCommand(git apply patch.diff, nil) = %+v; want hard %s denial", d, policy.RuleCommandSubstitution)
	}
	if !strings.Contains(strings.ToLower(d.Reason), "enterprise policy") {
		t.Errorf("EvaluateCommand(git apply patch.diff, nil) reason = %q; want enterprise policy mention", d.Reason)
	}

	// Control: read-only git apply --check remains allowed under a task allowing git *.
	task := &dc.Task{
		ID:              "TASK-ORG-CHECK",
		AllowedCommands: []string{"git *"},
	}
	ok, err := g.EvaluateCommand("git apply --check patch.diff", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(git apply --check patch.diff, task): %v", err)
	}
	if !ok.Clean() {
		t.Errorf("EvaluateCommand(git apply --check patch.diff, task) = %+v; want clean allow", ok)
	}

	// Control: with task == nil in advisory command mode, git apply patch.diff is
	// still hard-denied by enterprise policy while read-only git apply --check is
	// not blocked.
	adv := newGate(t, map[string]string{flags.PolicyCommandMode: flags.ModeAdvisory})
	adv.OrgForbiddenChanges = []string{"org_secret/**"}
	advDeny, err := adv.EvaluateCommand("git apply patch.diff", nil)
	if err != nil {
		t.Fatalf("advisory EvaluateCommand(git apply patch.diff, nil): %v", err)
	}
	if !advDeny.Blocked() || advDeny.Severity != policy.Hard || advDeny.Rule != policy.RuleCommandSubstitution {
		t.Errorf("advisory EvaluateCommand(git apply patch.diff, nil) = %+v; want hard %s denial", advDeny, policy.RuleCommandSubstitution)
	}
	advCheck, err := adv.EvaluateCommand("git apply --check patch.diff", nil)
	if err != nil {
		t.Fatalf("advisory EvaluateCommand(git apply --check patch.diff, nil): %v", err)
	}
	if advCheck.Blocked() {
		t.Errorf("advisory EvaluateCommand(git apply --check patch.diff, nil) = %+v; want not blocked", advCheck)
	}
}

func TestGateOrgForbiddenNewChildIsolation(t *testing.T) {
	parent := newGate(t, nil)
	parent.OrgForbiddenChanges = []string{"org_secret/**"}

	wtRoot := t.TempDir()
	child := parent.NewChild(wtRoot, "agent-1")
	if child == nil {
		t.Fatal("NewChild returned nil")
	}

	// Mutating parent's slice after NewChild must not affect child's enforcement.
	parent.OrgForbiddenChanges[0] = "other_secret/**"

	task := &dc.Task{
		ID: "TASK-ORG-4",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "src/calc.go", AllowedChange: dc.ChangeModify},
		},
	}

	d, err := child.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("child.EvaluateWrite(org_secret/policy.txt): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("child.EvaluateWrite(org_secret/policy.txt) = %+v; want hard %s denial", d, policy.RuleOrgForbiddenChange)
	}

	// Mutating child's slice must not affect parent's slice either.
	child.OrgForbiddenChanges[0] = "child_only/**"
	if parent.OrgForbiddenChanges[0] != "other_secret/**" {
		t.Fatalf("parent.OrgForbiddenChanges[0] = %q; want %q (child and parent must not share backing array)",
			parent.OrgForbiddenChanges[0], "other_secret/**")
	}

	// Control: allowed path in child remains cleanly allowed.
	ok, err := child.EvaluateWrite("src/calc.go", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("child.EvaluateWrite(src/calc.go): %v", err)
	}
	if !ok.Clean() {
		t.Errorf("child.EvaluateWrite(src/calc.go) = %+v; want clean allow", ok)
	}
}
