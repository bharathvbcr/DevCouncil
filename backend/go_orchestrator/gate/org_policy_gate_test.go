package gate

import (
	"errors"
	"strings"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// TestGateOrgPolicy_DirectWriteDeniedEvenWhenPlanned covers the negative-case
// corpus scenario (gate-org-forbidden-write): a task that explicitly plans
// org_secret/policy.txt must still be hard-denied under org.forbidden_change.
func TestGateOrgPolicy_DirectWriteDeniedEvenWhenPlanned(t *testing.T) {
	g := newGate(t, nil)
	g.OrgPolicy = policy.OrgPolicy{
		ForbiddenChanges: []string{"org_secret/**"},
	}

	task := &dc.Task{
		ID: "TASK-ORG-1",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "src/app.go", AllowedChange: dc.ChangeModify},
		},
	}

	d, err := g.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("EvaluateWrite(org_secret/policy.txt): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("EvaluateWrite(org_secret/policy.txt) = action=%s rule=%s severity=%s (%s); want hard %s denial",
			d.Action, d.Rule, d.Severity, d.Reason, policy.RuleOrgForbiddenChange)
	}

	// Control: non-forbidden planned write stays allowed under active OrgPolicy.
	ok, err := g.EvaluateWrite("src/app.go", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("EvaluateWrite(src/app.go): %v", err)
	}
	if !ok.Clean() {
		t.Fatalf("EvaluateWrite(src/app.go) = %+v; want clean allow", ok)
	}
}

// TestGateOrgPolicy_CommandRedirectAndUnscopedGitApply verifies that
// Gate.EvaluateCommand enforces OrgPolicy on shell redirects and binds
// OrgPolicyBound for unjudged writers like unscoped git apply, while keeping
// read-only git apply --check allowed.
func TestGateOrgPolicy_CommandRedirectAndUnscopedGitApply(t *testing.T) {
	g := newGate(t, nil)
	g.OrgPolicy = policy.OrgPolicy{
		ForbiddenChanges: []string{"org_secret/**"},
	}
	g.GlobalAllowedCommands = []string{"git *", "echo *"}

	task := &dc.Task{
		ID: "TASK-ORG-2",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "src/app.go", AllowedChange: dc.ChangeModify},
		},
		AllowedCommands: []string{"echo *", "git *"},
	}

	// Shell redirect to org-forbidden path must be hard-denied under org.forbidden_change.
	d, err := g.EvaluateCommand("echo x > org_secret/policy.txt", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(redirect): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("EvaluateCommand(echo x > org_secret/policy.txt) = action=%s rule=%s severity=%s (%s); want hard %s denial",
			d.Action, d.Rule, d.Severity, d.Reason, policy.RuleOrgForbiddenChange)
	}

	// Unscoped git apply must be hard-denied under command.substitution citing enterprise policy.
	unscoped, err := g.EvaluateCommand("git apply patch.diff", nil)
	if err != nil {
		t.Fatalf("EvaluateCommand(git apply patch.diff, nil): %v", err)
	}
	if !unscoped.Blocked() || unscoped.Action != policy.Deny || unscoped.Severity != policy.Hard || unscoped.Rule != policy.RuleCommandSubstitution {
		t.Fatalf("EvaluateCommand(git apply patch.diff, nil) = action=%s rule=%s severity=%s (%s); want hard %s denial",
			unscoped.Action, unscoped.Rule, unscoped.Severity, unscoped.Reason, policy.RuleCommandSubstitution)
	}
	if !strings.Contains(strings.ToLower(unscoped.Reason), "enterprise policy") {
		t.Fatalf("EvaluateCommand(git apply patch.diff, nil) reason = %q; want mention of enterprise policy", unscoped.Reason)
	}

	// Control: read-only git apply --check remains allowed under active OrgPolicy.
	check, err := g.EvaluateCommand("git apply --check patch.diff", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(git apply --check patch.diff): %v", err)
	}
	if !check.Clean() {
		t.Fatalf("EvaluateCommand(git apply --check patch.diff) = %+v; want clean allow", check)
	}

	// Control: redirect to a planned non-forbidden path stays allowed.
	okRedir, err := g.EvaluateCommand("echo x > src/app.go", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(echo x > src/app.go): %v", err)
	}
	if !okRedir.Clean() {
		t.Fatalf("EvaluateCommand(echo x > src/app.go) = %+v; want clean allow", okRedir)
	}
}

// TestGateOrgPolicy_SiblingWorktreeWriteDenied verifies that registered sibling
// worktree writes (git -C <sibling>) enforce active OrgPolicy.ForbiddenChanges
// as a hard org.forbidden_change denial.
func TestGateOrgPolicy_SiblingWorktreeWriteDenied(t *testing.T) {
	mainRoot, _, _ := setupGateWorktreeEnv(t)
	g := newGateAtRoot(t, mainRoot, nil)
	g.OrgPolicy = policy.OrgPolicy{
		ForbiddenChanges: []string{"org_secret/**"},
	}

	task := &dc.Task{
		ID: "TASK-ORG-SIB",
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/calc.go", AllowedChange: dc.ChangeModify},
		},
		AllowedCommands: []string{"git *"},
	}

	d, err := g.EvaluateCommand("git -C ../wt-b checkout -- org_secret/policy.txt", task)
	if err != nil {
		t.Fatalf("EvaluateCommand(sibling): %v", err)
	}
	if !d.Blocked() || d.Action != policy.Deny || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("sibling org-forbidden write = action=%s rule=%s severity=%s (%s); want hard %s denial",
			d.Action, d.Rule, d.Severity, d.Reason, policy.RuleOrgForbiddenChange)
	}
}

// TestGateOrgPolicy_ReloadPolicyUpdatesAndFailsClosed verifies that ReloadPolicy
// refreshes OrgPolicy atomically when a loader is configured, and retains the
// previously active OrgPolicy when the loader returns an error.
func TestGateOrgPolicy_ReloadPolicyUpdatesAndFailsClosed(t *testing.T) {
	g := newGate(t, nil)
	g.OrgPolicy = policy.OrgPolicy{
		ForbiddenChanges: []string{"org_secret/**"},
	}

	task := &dc.Task{
		ID: "TASK-ORG-RELOAD",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "corp_locked/keys.yaml", AllowedChange: dc.ChangeModify},
		},
	}

	// Initially corp_locked/keys.yaml is allowed and org_secret/policy.txt is denied.
	if d, err := g.EvaluateWrite("corp_locked/keys.yaml", task, dc.OpWrite); err != nil || !d.Clean() {
		t.Fatalf("before reload corp_locked/keys.yaml = %+v (err=%v); want clean allow", d, err)
	}
	if d, err := g.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite); err != nil || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("before reload org_secret/policy.txt = %+v (err=%v); want %s", d, err, policy.RuleOrgForbiddenChange)
	}

	// Configure a loader that updates ForbiddenChanges to cover corp_locked/** as well.
	var (
		mu         sync.Mutex
		nextPolicy = policy.OrgPolicy{ForbiddenChanges: []string{"org_secret/**", "corp_locked/**"}}
		loadErr    error
	)
	g.OrgPolicyLoader = func() (policy.OrgPolicy, error) {
		mu.Lock()
		defer mu.Unlock()
		if loadErr != nil {
			return policy.OrgPolicy{}, loadErr
		}
		return nextPolicy, nil
	}

	if err := g.ReloadPolicy(); err != nil {
		t.Fatalf("ReloadPolicy (success): %v", err)
	}

	d, err := g.EvaluateWrite("corp_locked/keys.yaml", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("after reload EvaluateWrite(corp_locked/keys.yaml): %v", err)
	}
	if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("after reload corp_locked/keys.yaml = %+v; want hard %s denial", d, policy.RuleOrgForbiddenChange)
	}

	// Now make the loader fail and also toggle a grant flag; ReloadPolicy must
	// return an error and keep the previously active OrgPolicy patterns intact.
	mu.Lock()
	loadErr = errors.New("enterprise policy store unreachable")
	mu.Unlock()

	if err := g.Flags.Set(flags.Human, flags.GrantsAgentEnabled, "false"); err != nil {
		t.Fatalf("Flags.Set: %v", err)
	}
	if err := g.ReloadPolicy(); err == nil {
		t.Fatal("ReloadPolicy with failing OrgPolicyLoader reported nil error")
	}

	// Active OrgPolicy patterns must still be enforced after reload failure.
	for _, path := range []string{"org_secret/policy.txt", "corp_locked/keys.yaml"} {
		d, err := g.EvaluateWrite(path, task, dc.OpWrite)
		if err != nil {
			t.Fatalf("after failed reload EvaluateWrite(%q): %v", path, err)
		}
		if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
			t.Fatalf("after failed reload %q = %+v; want hard %s denial retained", path, d, policy.RuleOrgForbiddenChange)
		}
	}
}

// TestGateOrgPolicy_PropagatesToChildAndSeesParentReload verifies that NewChild
// propagates OrgPolicy and that existing child gates immediately enforce a
// parent's reloaded OrgPolicy.
func TestGateOrgPolicy_PropagatesToChildAndSeesParentReload(t *testing.T) {
	parent := newGate(t, nil)
	parent.OrgPolicy = policy.OrgPolicy{
		ForbiddenChanges: []string{"org_secret/**"},
	}
	child := parent.NewChild(t.TempDir(), "worker-org")

	task := &dc.Task{
		ID: "TASK-ORG-CHILD",
		PlannedFiles: []dc.PlannedFile{
			{Path: "org_secret/policy.txt", AllowedChange: dc.ChangeModify},
			{Path: "corp_locked/keys.yaml", AllowedChange: dc.ChangeModify},
		},
	}

	d, err := child.EvaluateWrite("org_secret/policy.txt", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("child EvaluateWrite(org_secret/policy.txt): %v", err)
	}
	if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("child EvaluateWrite(org_secret/policy.txt) = %+v; want hard %s denial", d, policy.RuleOrgForbiddenChange)
	}

	// Reload parent with an expanded OrgPolicy; existing child must see it immediately.
	parent.OrgPolicyLoader = func() (policy.OrgPolicy, error) {
		return policy.OrgPolicy{ForbiddenChanges: []string{"org_secret/**", "corp_locked/**"}}, nil
	}
	if err := parent.ReloadPolicy(); err != nil {
		t.Fatalf("parent.ReloadPolicy: %v", err)
	}

	d2, err := child.EvaluateWrite("corp_locked/keys.yaml", task, dc.OpWrite)
	if err != nil {
		t.Fatalf("child EvaluateWrite(corp_locked/keys.yaml) after parent reload: %v", err)
	}
	if !d2.Blocked() || d2.Severity != policy.Hard || d2.Rule != policy.RuleOrgForbiddenChange {
		t.Fatalf("child EvaluateWrite(corp_locked/keys.yaml) after parent reload = %+v; want hard %s denial", d2, policy.RuleOrgForbiddenChange)
	}
}
