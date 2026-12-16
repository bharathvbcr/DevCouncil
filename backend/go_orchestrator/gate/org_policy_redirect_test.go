package gate

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestEvaluateRedirectsOpsInRootWithOptions_OrgPolicyRefusesUnjudgedWriters(t *testing.T) {
	root := t.TempDir()
	allowAll := func(target string, _ dc.Operation) (policy.Decision, error) {
		return policy.Decision{Action: policy.Allow, Target: target}, nil
	}
	evalSibling := func(siblingRoot, target string, op dc.Operation) (policy.Decision, error) {
		return EvaluateSiblingHardRules(siblingRoot, target, op, true, nil, nil), nil
	}

	for _, command := range []string{
		"git apply patch.diff",
		"patch -p1 < patch.diff",
		"xargs rm",
		"find . -delete",
	} {
		refusal, err := EvaluateRedirectsOpsInRootWithOptions(
			command, root, "",
			RedirectOptions{ScopeBound: false, OrgPolicyBound: true},
			allowAll, evalSibling,
		)
		if err != nil {
			t.Fatalf("EvaluateRedirectsOpsInRootWithOptions(%q): %v", command, err)
		}
		if !refusal.Refused {
			t.Fatalf("%q was not refused under OrgPolicyBound=true", command)
		}
		if refusal.Decision.Action != policy.Deny ||
			refusal.Decision.Severity != policy.Hard ||
			refusal.Decision.Rule != policy.RuleCommandSubstitution {
			t.Errorf("%q = %+v; want hard %s denial", command, refusal.Decision, policy.RuleCommandSubstitution)
		}
		if !strings.Contains(strings.ToLower(refusal.Decision.Reason), "enterprise policy") {
			t.Errorf("%q reason = %q; want enterprise policy mention", command, refusal.Decision.Reason)
		}
		if strings.Contains(refusal.Decision.Reason, "This task has a declared scope") {
			t.Errorf("%q reason = %q; must not claim a task scope is active when ScopeBound=false", command, refusal.Decision.Reason)
		}
	}

	// Read-only forms of git apply and patch remain allowed.
	for _, command := range []string{
		"git apply --check patch.diff",
		"git apply --stat patch.diff",
		"patch --dry-run -p1 < patch.diff",
	} {
		refusal, err := EvaluateRedirectsOpsInRootWithOptions(
			command, root, "",
			RedirectOptions{ScopeBound: false, OrgPolicyBound: true},
			allowAll, evalSibling,
		)
		if err != nil {
			t.Fatalf("EvaluateRedirectsOpsInRootWithOptions(%q): %v", command, err)
		}
		if refusal.Refused {
			t.Errorf("read-only %q was refused under OrgPolicyBound=true: %+v", command, refusal)
		}
	}

	// With both ScopeBound and OrgPolicyBound false, unjudged writers are unchanged.
	refusal, err := EvaluateRedirectsOpsInRootWithOptions(
		"git apply patch.diff", root, "",
		RedirectOptions{ScopeBound: false, OrgPolicyBound: false},
		allowAll, evalSibling,
	)
	if err != nil {
		t.Fatalf("EvaluateRedirectsOpsInRootWithOptions: %v", err)
	}
	if refusal.Refused {
		t.Errorf("git apply refused when neither scope nor org policy is bound: %+v", refusal)
	}
}
