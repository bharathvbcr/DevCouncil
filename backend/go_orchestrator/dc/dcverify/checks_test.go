package dcverify

import (
	"context"
	"strings"
	"testing"
)

func TestChecksFallbackSynthesisForLegacyV2Binary(t *testing.T) {
	// Simulate an older v2 dcverify binary that omits the canonical "checks" field.
	legacyReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":["README.md"],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["README.md"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"README.md","added_lines":1,"substantive_lines":1}]}}`

	c := New("fake-dcverify", t.TempDir())
	c.Runner = func(_ context.Context, _ ExecRequest) ExecResult {
		return ExecResult{Stdout: []byte(legacyReply)}
	}

	res, err := c.Check(context.Background(), Request{Diff: "diff --git a/README.md b/README.md\n+hi\n"})
	if err != nil {
		t.Fatalf("legacy v2 reply failed: %v", err)
	}
	if len(res.Checks) != len(BuiltInCheckNames) {
		t.Fatalf("len(Checks) = %d, want %d: %+v", len(res.Checks), len(BuiltInCheckNames), res.Checks)
	}
	byName := make(map[string]CheckEntry, len(res.Checks))
	for i, chk := range res.Checks {
		if i > 0 && res.Checks[i-1].Name >= chk.Name {
			t.Fatalf("Checks not sorted: %+v", res.Checks)
		}
		byName[chk.Name] = chk
	}
	if byName[GateAssertFreeTest].Status != CheckStatusNotApplicable {
		t.Errorf("assert_free_test = %+v, want not_applicable", byName[GateAssertFreeTest])
	}
	if byName[GateDiffCoverage].Status != CheckStatusNotRun {
		t.Errorf("diff_coverage = %+v, want not_run", byName[GateDiffCoverage])
	}
	if byName[GateSecretScan].Status != CheckStatusPassed {
		t.Errorf("secret_scan = %+v, want passed", byName[GateSecretScan])
	}
}

func TestChecksValidationFailsClosedOnMalformedChecks(t *testing.T) {
	basePrefix := `{"ok":true,"schema_version":2,"files":0,"in_scope":[],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]},"checks":`

	cases := []struct {
		name    string
		checks  string
		wantErr string
	}{
		{
			name:    "empty_checks_array",
			checks:  `[]`,
			wantErr: "empty checks array",
		},
		{
			name:    "unknown_status",
			checks:  `[{"name":"assert_free_test","status":"maybe","reason_code":""}]`,
			wantErr: "unknown status",
		},
		{
			name:    "unsorted_checks",
			checks:  `[{"name":"stub_detection","status":"passed","reason_code":""},{"name":"assert_free_test","status":"passed","reason_code":""}]`,
			wantErr: "not strictly sorted",
		},
		{
			name:    "missing_builtin_check",
			checks:  `[{"name":"assert_free_test","status":"passed","reason_code":""}]`,
			wantErr: "omitted required built-in check",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := New("fake-dcverify", t.TempDir())
			c.Runner = func(_ context.Context, _ ExecRequest) ExecResult {
				return ExecResult{Stdout: []byte(basePrefix + tc.checks + "}")}
			}
			_, err := c.Check(context.Background(), Request{Diff: ""})
			if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantErr)
			}
		})
	}
}
