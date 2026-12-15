package prgate

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestEvaluatePreservesRedactedDevMapEvidenceAndAffectedTests(t *testing.T) {
	in := EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			ChangedFiles: []string{"pkg/api.go", ".env.production"},
		},
		Blast: &devmap.Blast{
			Change:   testBase + ".." + testHead,
			Complete: true,
			ChangedFiles: []devmap.BlastChangedFile{
				{Path: "pkg/api.go", Status: "modified"},
				{Path: ".env.production", Status: "modified"},
			},
			Tests: []devmap.BlastTest{
				{Distance: 1, Path: "pkg/api_test.go"},
				{Distance: 2, Path: "pkg/handler_test.go"},
				{Distance: 1, Path: ".env.production"},
			},
		},
		Breaking: &devmap.BreakingCheckReport{
			Schema:                       devmap.BreakingCheckSchemaVersion,
			BaseSHA:                      testBase,
			HeadSHA:                      testHead,
			Verdict:                      "blocking",
			BlockingCount:                2,
			BrokenCallersCount:           2,
			TransitiveBrokenCallersCount: 0,
			Findings: []devmap.BreakingFinding{
				{
					ID:                  "bc-1",
					Kind:                "signature_changed",
					Severity:            "blocking",
					Blocking:            true,
					FilePath:            "pkg/api.go",
					Line:                42,
					SymbolName:          "pkg/api.go::ChargeCustomer",
					DirectBrokenCallers: 2,
					Summary:             "signature changed; leaked token ghp_1234567890abcdefghij1234567890 must be redacted",
				},
				{
					ID:                  "bc-secret-path",
					Kind:                "symbol_removed",
					Severity:            "blocking",
					Blocking:            true,
					FilePath:            ".env.production",
					Line:                3,
					SymbolName:          "SECRET_ENV_SYMBOL_MUST_NOT_APPEAR",
					DirectBrokenCallers: 1,
					Summary:             "SECRET_ENV_SUMMARY_MUST_NOT_APPEAR",
				},
			},
		},
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/api.go",
				Report: &devmap.PreviewReport{
					FilePath:        "pkg/api.go",
					ParseStatus:     "Parsed",
					DeltaAvailable:  true,
					FileIsIndexed:   true,
					ComparedAgainst: "disk",
					Symbols: []devmap.PreviewSymbol{
						{
							SymbolName:    "ChargeCustomer",
							QualifiedName: "pkg/api.go::ChargeCustomer",
							Kind:          "Function",
							Change:        devmap.PreviewChangeSignatureChanged,
							Was:           "func ChargeCustomer(id string)",
							Now:           "func ChargeCustomer(id string, token string) // ghp_1234567890abcdefghij1234567890",
						},
					},
					BrokenCallers: devmap.PreviewCallersPage{
						Total: 2,
						Items: []devmap.PreviewCaller{
							{TargetSymbol: "pkg/api.go::ChargeCustomer", CallerFile: "pkg/checkout.go", CallerSymbol: "Checkout", Confidence: 0.95},
							{TargetSymbol: "pkg/api.go::ChargeCustomer", CallerFile: ".env.production", CallerSymbol: "EnvCaller", Confidence: 0.9},
						},
					},
				},
			},
		},
	}

	rep := Evaluate(in)
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail {
		t.Fatalf("expected failure/exit 1, got %s/%d", rep.Outcome, rep.ExitCode)
	}
	// BreakingCheck + Preview for pkg/api.go::ChargeCustomer must collapse into 1 finding,
	// leaving 2 total findings (pkg/api.go + withheld secret path).
	if len(rep.Findings) != 2 {
		t.Fatalf("expected 2 deduplicated findings, got %d: %+v", len(rep.Findings), rep.Findings)
	}
	if rep.Summary.BlockingFindings != 2 {
		t.Fatalf("expected Summary.BlockingFindings=2, got %d", rep.Summary.BlockingFindings)
	}

	var apiFinding, secretFinding FindingItem
	for _, f := range rep.Findings {
		if f.Path == "pkg/api.go" {
			apiFinding = f
		} else {
			secretFinding = f
		}
	}
	if apiFinding.Symbol != "pkg/api.go::ChargeCustomer" || apiFinding.Line != 42 {
		t.Fatalf("expected merged symbol and line=42, got %+v", apiFinding)
	}
	if len(apiFinding.Callers) != 2 || apiFinding.Callers[0] != "pkg/checkout.go" || apiFinding.Callers[1] != policy.WithheldSecretPath {
		t.Fatalf("expected redacted sorted callers, got %+v", apiFinding.Callers)
	}
	if strings.Contains(apiFinding.EvidenceSummary, "ghp_1234567890abcdefghij1234567890") {
		t.Fatalf("unredacted GitHub token leaked into EvidenceSummary: %q", apiFinding.EvidenceSummary)
	}
	if !strings.Contains(apiFinding.EvidenceSummary, "[REDACTED:github-token]") {
		t.Fatalf("expected redacted token marker in EvidenceSummary, got %q", apiFinding.EvidenceSummary)
	}

	if secretFinding.Path != policy.WithheldSecretPath || secretFinding.Symbol != "" || secretFinding.EvidenceSummary != "" {
		t.Fatalf("secret path finding must withhold path, symbol, and evidence: %+v", secretFinding)
	}

	md := RenderMarkdown(rep)
	jsonBytes, err := RenderJSON(rep)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	js := string(jsonBytes)

	for _, want := range []string{
		"#### Affected Test Files",
		"`pkg/api_test.go`",
		"`pkg/handler_test.go`",
		"ChargeCustomer",
		"`pkg/checkout.go`",
	} {
		if !strings.Contains(md, want) {
			t.Errorf("RenderMarkdown missing %q:\n%s", want, md)
		}
	}
	for _, wantJSON := range []string{
		`"symbol": "pkg/api.go::ChargeCustomer"`,
		`"pkg/checkout.go"`,
		`"pkg/api_test.go"`,
	} {
		if !strings.Contains(js, wantJSON) {
			t.Errorf("RenderJSON missing %q:\n%s", wantJSON, js)
		}
	}
	for _, forbidden := range []string{
		".env.production",
		"SECRET_ENV_SYMBOL_MUST_NOT_APPEAR",
		"SECRET_ENV_SUMMARY_MUST_NOT_APPEAR",
		"ghp_1234567890abcdefghij1234567890",
	} {
		if strings.Contains(md, forbidden) {
			t.Errorf("RenderMarkdown leaked forbidden token %q:\n%s", forbidden, md)
		}
		if strings.Contains(js, forbidden) {
			t.Errorf("RenderJSON leaked forbidden token %q:\n%s", forbidden, js)
		}
	}
}

func TestDeduplicateBreakingFindingsAcrossAllThreeEngines(t *testing.T) {
	line := 27
	in := EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range: verify.RangeResult{
			Status:       "verified",
			Passed:       true,
			ChangedFiles: []string{"pkg/orders.go"},
		},
		Blast: &devmap.Blast{
			Change:       testBase + ".." + testHead,
			Complete:     true,
			ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/orders.go", Status: "modified"}},
		},
		Breaking: &devmap.BreakingCheckReport{
			Schema:  devmap.BreakingCheckSchemaVersion,
			BaseSHA: testBase,
			HeadSHA: testHead,
			Verdict: "blocking",
			Findings: []devmap.BreakingFinding{
				{
					ID:                  "bc-sig",
					Kind:                "signature_changed",
					Severity:            "blocking",
					Blocking:            true,
					FilePath:            "pkg/orders.go",
					Line:                line,
					SymbolName:          "pkg/orders.go::CreateOrder",
					DirectBrokenCallers: 1,
					Summary:             "CreateOrder signature changed",
				},
				{
					ID:         "bc-route",
					Kind:       "route_shape_mismatch",
					Severity:   "blocking",
					Blocking:   true,
					FilePath:   "pkg/orders.go",
					Line:       88,
					SymbolName: "GET /api/v1/orders",
					Summary:    "missing total_cents in handler response",
				},
			},
		},
		DiffCheck: &devmap.DiffCheck{
			Change:       testBase + ".." + testHead,
			BaseSHA:      testBase,
			HeadSHA:      testHead,
			Complete:     true,
			FilesTotal:   1,
			FilesChecked: 1,
			Findings: []devmap.DiffCheckFinding{
				{
					Kind:          "breaking_signature_changed",
					Path:          "pkg/orders.go",
					Line:          &line,
					Symbol:        "CreateOrder",
					QualifiedName: "pkg/orders.go::CreateOrder",
					BrokenCallers: []devmap.DiffCheckCaller{{CallerFile: "pkg/web/orders.go", CallerSymbol: "HandleCreate"}},
				},
			},
		},
		Previews: []PreviewCheckResult{
			{
				Path: "pkg/orders.go",
				Report: &devmap.PreviewReport{
					FilePath:        "pkg/orders.go",
					ParseStatus:     "Parsed",
					DeltaAvailable:  true,
					FileIsIndexed:   true,
					ComparedAgainst: "disk",
					Symbols: []devmap.PreviewSymbol{
						{
							SymbolName:    "CreateOrder",
							QualifiedName: "pkg/orders.go::CreateOrder",
							Change:        devmap.PreviewChangeSignatureChanged,
						},
					},
					BrokenCallers: devmap.PreviewCallersPage{
						Total: 1,
						Items: []devmap.PreviewCaller{
							{TargetSymbol: "pkg/orders.go::CreateOrder", CallerFile: "pkg/cli/orders.go", CallerSymbol: "RunOrder"},
						},
					},
				},
			},
		},
		ShapeCheck: &devmap.ShapeCheckReport{
			Scan: devmap.RouteScanStatus{Complete: true},
			Mismatches: []devmap.ShapeCheckItem{
				{
					RouteID:          "GET /api/v1/orders",
					Verb:             "GET",
					Route:            "/api/v1/orders",
					MissingInHandler: []string{"total_cents"},
					Mismatch:         true,
					ConsumerCount:    3,
				},
			},
		},
	}

	rep := Evaluate(in)
	if len(rep.Findings) != 2 {
		t.Fatalf("expected 2 unique breaking findings after deduplication across BreakingCheck, DiffCheck, Preview, and ShapeCheck; got %d: %+v", len(rep.Findings), rep.Findings)
	}
	if rep.Summary.BlockingFindings != 2 {
		t.Fatalf("expected Summary.BlockingFindings=2, got %d", rep.Summary.BlockingFindings)
	}

	// Verify callers from DiffCheck and Preview were merged into the single CreateOrder finding.
	var orderFinding FindingItem
	for _, f := range rep.Findings {
		if strings.Contains(f.Symbol, "CreateOrder") {
			orderFinding = f
		}
	}
	if orderFinding.Line != line {
		t.Fatalf("expected preserved line %d, got %d", line, orderFinding.Line)
	}
	if len(orderFinding.Callers) != 2 || orderFinding.Callers[0] != "pkg/cli/orders.go" || orderFinding.Callers[1] != "pkg/web/orders.go" {
		t.Fatalf("expected merged sorted callers from DiffCheck and Preview, got %+v", orderFinding.Callers)
	}
}

func TestGitHubClientCreatePullRequestReview(t *testing.T) {
	var gotPath, gotMethod, gotAuth string
	var gotReq PullRequestReviewRequest

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotMethod = r.Method
		gotAuth = r.Header.Get("Authorization")
		if err := json.NewDecoder(r.Body).Decode(&gotReq); err != nil {
			t.Fatalf("decode review body: %v", err)
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"id":9001,"html_url":"https://github.com/octo/repo/pull/42#pullrequestreview-9001"}`))
	}))
	defer srv.Close()

	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review_tok"}
	resp, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: testHead,
		Body:     "DevCouncil review summary",
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{
			{Path: "pkg/api.go", Line: 42, Side: "RIGHT", Body: "Broken caller in `pkg/checkout.go`"},
		},
	})
	if err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if gotMethod != http.MethodPost || gotPath != "/repos/octo/repo/pulls/42/reviews" || gotAuth != "Bearer ghs_review_tok" {
		t.Fatalf("unexpected request: method=%s path=%s auth=%s", gotMethod, gotPath, gotAuth)
	}
	if resp.ID != 9001 || len(gotReq.Comments) != 1 || gotReq.Comments[0].Path != "pkg/api.go" || gotReq.Comments[0].Line != 42 {
		t.Fatalf("unexpected response/body: resp=%+v req=%+v", resp, gotReq)
	}

	// Reject invalid SHA, event, path, and empty payload.
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: "not-a-sha", Body: "x", Event: "COMMENT",
	}); err == nil {
		t.Fatal("expected error for invalid commit_id")
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: testHead, Body: "x", Event: "INVALID",
	}); err == nil {
		t.Fatal("expected error for invalid event")
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: testHead, Event: "COMMENT",
		Comments: []PullRequestReviewComment{{Path: "../escape.go", Line: 1, Body: "x"}},
	}); err == nil {
		t.Fatal("expected error for invalid comment path")
	}
}
