package workflow

import (
	"strings"
	"testing"
)

func TestEvalConditionValidExpressions(t *testing.T) {
	tests := []struct {
		name string
		expr string
		want bool
	}{
		{name: "literal true", expr: "true", want: true},
		{name: "literal false", expr: "false", want: false},
		{name: "negate true", expr: "!true", want: false},
		{name: "negate false", expr: "!false", want: true},
		{name: "double negation", expr: "!!true", want: true},
		{name: "quoted string equality match", expr: `"prod" == "prod"`, want: true},
		{name: "quoted string equality mismatch", expr: `"prod" == "staging"`, want: false},
		{name: "single quoted inequality", expr: `'staging' != 'prod'`, want: true},
		{name: "bareword equals quoted", expr: `prod == "prod"`, want: true},
		{name: "bareword with hyphen", expr: `us-east-1 == "us-east-1"`, want: true},
		{name: "bool compared to quoted string neq", expr: `false != "true"`, want: true},
		{name: "bool compared to quoted string eq", expr: `true == "true"`, want: true},
		{name: "compound and true", expr: `prod == "prod" && false != "true"`, want: true},
		{name: "compound and false", expr: `prod == "prod" && true != "true"`, want: false},
		{name: "compound or", expr: `staging == "prod" || true`, want: true},
		{name: "precedence and before or", expr: `true || false && false`, want: true},
		{name: "parentheses override precedence", expr: `(true || false) && false`, want: false},
		{name: "negated group", expr: `!(staging == "prod" || dev == "prod")`, want: true},
		{name: "nested parentheses", expr: `(("a" == "a") && !("b" == "c"))`, want: true},
		{name: "escaped quotes in string", expr: `"a\"b" == "a\"b"`, want: true},
		{name: "empty quoted strings equal", expr: `"" == ""`, want: true},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := evalCondition(tc.expr)
			if err != nil {
				t.Fatalf("evalCondition(%q) unexpected error: %v", tc.expr, err)
			}
			if got != tc.want {
				t.Fatalf("evalCondition(%q) = %v, want %v", tc.expr, got, tc.want)
			}
		})
	}
}

func TestEvalConditionFailsClosed(t *testing.T) {
	tests := []struct {
		name string
		expr string
	}{
		{name: "empty string", expr: ""},
		{name: "whitespace only", expr: "   \t  "},
		{name: "unresolved placeholder", expr: `{{ env }} == "prod"`},
		{name: "unresolved placeholder inside quotes", expr: `"{{ env }}" == "prod"`},
		{name: "unsupported greater-than", expr: `5 > 3`},
		{name: "unsupported less-than", expr: `1 < 2`},
		{name: "unsupported single equals", expr: `"a" = "a"`},
		{name: "unsupported single ampersand", expr: `true & false`},
		{name: "unsupported single pipe", expr: `true | false`},
		{name: "unsupported subtraction", expr: `a - b`},
		{name: "unclosed parenthesis", expr: `(true && false`},
		{name: "extra closing parenthesis", expr: `true)`},
		{name: "dangling and", expr: `true &&`},
		{name: "leading and", expr: `&& true`},
		{name: "missing lhs equality", expr: `== "prod"`},
		{name: "unterminated string", expr: `"prod == "prod"`},
		{name: "trailing token", expr: `true false`},
		{name: "chained equality", expr: `"a" == "a" == "a"`},
		{name: "non-boolean string literal", expr: `"hello"`},
		{name: "non-boolean bareword", expr: `prod`},
		{name: "negate non-boolean", expr: `!"hello"`},
		{name: "and with non-boolean", expr: `true && "hello"`},
		{name: "or with non-boolean", expr: `"hello" || true`},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got, err := evalCondition(tc.expr)
			if err == nil {
				t.Fatalf("evalCondition(%q) expected error, got (%v, nil)", tc.expr, got)
			}
			if got {
				t.Fatalf("evalCondition(%q) returned true on error: %v", tc.expr, err)
			}
		})
	}
}

func TestExecuteLoopCompoundConditionAndFailClosed(t *testing.T) {
	tmpDir := t.TempDir()

	def := &WorkflowDefinition{
		Name: "compound-cond-flow",
		Variables: map[string]string{
			"env":     "prod",
			"dry_run": "false",
		},
		Steps: []StepDefinition{
			{
				ID:        "check-deploy",
				Type:      StepTypeIf,
				Condition: `{{ env }} == "prod" && {{ dry_run }} != "true"`,
				ThenStep:  "deploy-step",
				ElseStep:  "skip-step",
			},
			{
				ID:      "deploy-step",
				Type:    StepTypeCommand,
				Command: "echo deployed-prod",
			},
			{
				ID:      "skip-step",
				Type:    StepTypeCommand,
				Command: "echo skipped",
			},
		},
	}

	// Test true branch: check-deploy -> deploy-step
	state, err := StartWorkflow(tmpDir, def, nil, "")
	if err != nil {
		t.Fatalf("StartWorkflow failed: %v", err)
	}
	if state.Status != "completed" {
		t.Fatalf("expected completed, got %s", state.Status)
	}
	if res := state.StepResults["deploy-step"]; res.Status != "completed" || res.Output != "deployed-prod" {
		t.Fatalf("expected deploy-step to run, got %+v", res)
	}

	// Test false branch via variable override: check-deploy -> skip-step
	state2, err := StartWorkflow(tmpDir, def, map[string]string{"dry_run": "true"}, "")
	if err != nil {
		t.Fatalf("StartWorkflow (dry_run=true) failed: %v", err)
	}
	if _, ranDeploy := state2.StepResults["deploy-step"]; ranDeploy {
		t.Fatalf("deploy-step should not have run when dry_run=true")
	}
	if res := state2.StepResults["skip-step"]; res.Status != "completed" || res.Output != "skipped" {
		t.Fatalf("expected skip-step to run, got %+v", res)
	}

	// Test fail-closed on unresolved placeholder in condition
	badDef := &WorkflowDefinition{
		Name: "unresolved-cond-flow",
		Steps: []StepDefinition{
			{
				ID:        "bad-cond",
				Type:      StepTypeSwitch,
				Condition: `{{ missing_var }} == "prod"`,
				ThenStep:  "after",
			},
			{
				ID:      "after",
				Type:    StepTypeCommand,
				Command: "echo should-not-run",
			},
		},
	}

	badState, err := StartWorkflow(tmpDir, badDef, nil, "")
	if err == nil {
		t.Fatalf("expected error on unresolved placeholder condition, got nil")
	}
	if !strings.Contains(err.Error(), "unresolved placeholder") {
		t.Errorf("expected unresolved placeholder error, got: %v", err)
	}
	if badState == nil || badState.Status != "failed" {
		t.Fatalf("expected failed state, got %+v", badState)
	}
	if _, ranAfter := badState.StepResults["after"]; ranAfter {
		t.Fatalf("subsequent step should not run after failed condition")
	}
}
