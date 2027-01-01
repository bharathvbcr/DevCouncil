package prgateapp

import (
	"context"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

func boolPtr(v bool) *bool { return &v }

func TestHasBlockingCollisionAndCheckRunGateOnMergeQueuePlanConflicts(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())

	tests := []struct {
		name string
		plan *devmap.MergeQueuePlanReport
	}{
		{
			name: "status_conflicts",
			plan: &devmap.MergeQueuePlanReport{
				Status:            "conflicts",
				Verified:          true,
				CSRGraphAvailable: true,
				HasConflicts:      boolPtr(true),
				TargetsRequested:  2,
				TargetsAnalyzed:   2,
				Targets: []devmap.MergeQueueTargetRisk{
					{Target: testHeadSHA, RiskScore: 40, RiskTier: "medium", BlastRadius: 2, ConflictDegree: 1, BatchIndex: 1, Rank: 2},
					{Target: "3333333333333333333333333333333333333333", RiskScore: 10, RiskTier: "low", BlastRadius: 1, ConflictDegree: 1, BatchIndex: 0, Rank: 1},
				},
				ConflictMatrix: []devmap.MergeQueueConflictEdge{
					{
						TargetA:             testHeadSHA,
						TargetB:             "3333333333333333333333333333333333333333",
						Relation:            "same_csr_node",
						DirectSymbolOverlap: 1,
					},
				},
			},
		},
		{
			name: "has_conflicts_true_even_if_status_clean",
			plan: &devmap.MergeQueuePlanReport{
				Status:            "clean",
				Verified:          true,
				CSRGraphAvailable: true,
				HasConflicts:      boolPtr(true),
				TargetsRequested:  2,
				TargetsAnalyzed:   2,
				Targets: []devmap.MergeQueueTargetRisk{
					{Target: testHeadSHA, RiskScore: 25, RiskTier: "low", BatchIndex: 0, Rank: 1},
				},
				ConflictMatrix: []devmap.MergeQueueConflictEdge{
					{
						TargetA:           testHeadSHA,
						TargetB:           "3333333333333333333333333333333333333333",
						Relation:          "caller_callee_1hop",
						CallerCalleeLinks: 1,
					},
				},
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			report := DedupReport{
				BaseRef:           "main",
				BaseSHA:           testBaseSHA,
				HeadSHA:           testHeadSHA,
				InspectedSiblings: 1,
				FetchedSiblings:   1,
				MergeQueuePlan:    tc.plan,
			}
			if !report.HasBlockingCollision() {
				t.Fatalf("expected HasBlockingCollision() == true for conflicting MergeQueuePlan")
			}

			cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, report)
			if cr.Conclusion != "failure" {
				t.Fatalf("expected Conclusion == failure on MergeQueuePlan conflict, got %q (title=%q)", cr.Conclusion, cr.Output.Title)
			}
			if !strings.Contains(cr.Output.Title, "merge-queue") || !strings.Contains(cr.Output.Title, "rank ") || !strings.Contains(cr.Output.Title, "batch ") {
				t.Fatalf("expected Check Run title to surface merge-queue metadata (rank/batch), got %q", cr.Output.Title)
			}
		})
	}
}

func TestHasBlockingCollisionAndCheckRunGateOnMergeQueuePlanDegradedOrUnverified(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())

	tests := []struct {
		name string
		plan *devmap.MergeQueuePlanReport
	}{
		{
			name: "status_degraded",
			plan: &devmap.MergeQueuePlanReport{
				Status:         "degraded",
				Verified:       false,
				DegradedReason: "CSR graph sidecar unavailable; rebuild index with devmap build",
			},
		},
		{
			name: "verified_false_even_if_status_clean",
			plan: &devmap.MergeQueuePlanReport{
				Status:         "clean",
				Verified:       false,
				DegradedReason: "plan truncated by budget",
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			report := DedupReport{
				BaseRef:           "main",
				BaseSHA:           testBaseSHA,
				HeadSHA:           testHeadSHA,
				InspectedSiblings: 1,
				FetchedSiblings:   1,
				MergeQueuePlan:    tc.plan,
			}
			if !report.HasBlockingCollision() {
				t.Fatalf("expected HasBlockingCollision() == true for degraded/unverified MergeQueuePlan")
			}

			cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, report)
			if cr.Conclusion != "failure" {
				t.Fatalf("expected Conclusion == failure on degraded/unverified MergeQueuePlan, got %q (title=%q)", cr.Conclusion, cr.Output.Title)
			}
			if !strings.Contains(cr.Output.Title, "verified=false") {
				t.Fatalf("expected Check Run title to include verified=false, got %q", cr.Output.Title)
			}
			if !strings.Contains(cr.Output.Summary, "Remediation:") {
				t.Fatalf("expected Check Run summary to include remediation note, got:\n%s", cr.Output.Summary)
			}
		})
	}
}

// The check run is public text. A target that conflicts with the base must be
// shown as excluded with its cause, not as a batch that does not exist, and a
// secret-spelled path must not be named.
func TestCheckRunShowsBaseConflictsAsExcludedAndWithholdsSecretPaths(t *testing.T) {
	const secret = "deploy/.env.production"
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())

	plan := &devmap.MergeQueuePlanReport{
		Status:       "conflicts",
		Verified:     true,
		HasConflicts: boolPtr(true),
		Targets: []devmap.MergeQueueTargetRisk{
			{Target: "3333333333333333333333333333333333333333", RiskTier: "low", Rank: 1},
			{Target: testHeadSHA, RiskTier: "low", BatchIndex: 1, Rank: 2, ConflictsWithBase: true, BaseConflictPaths: []string{secret, "Cargo.toml"}},
		},
		BaseConflicts:     []devmap.MergeQueueBaseConflict{{Target: testHeadSHA, Paths: []string{secret, "Cargo.toml"}}},
		CompatibleBatches: []devmap.CompatibleBatch{{Targets: []string{"3333333333333333333333333333333333333333"}}},
	}
	cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{HeadSHA: testHeadSHA, MergeQueuePlan: plan})
	if cr.Conclusion != "failure" {
		t.Fatalf("conclusion = %q, want failure", cr.Conclusion)
	}
	for _, want := range []string{"1 target(s) against the base", "rank 2, excluded: conflicts with base"} {
		if !strings.Contains(cr.Output.Title, want) {
			t.Errorf("title lacks %q: %q", want, cr.Output.Title)
		}
	}
	for _, want := range []string{"| 0 | Batch 1 |", "| 0 | excluded: conflicts with base |", "**Base Conflicts**", "`Cargo.toml`"} {
		if !strings.Contains(cr.Output.Summary, want) {
			t.Errorf("summary lacks %q:\n%s", want, cr.Output.Summary)
		}
	}
	if out := cr.Output.Title + cr.Output.Summary; strings.Contains(strings.ToLower(out), "batch 2") || strings.Contains(out, secret) {
		t.Errorf("the check run names a batch that does not exist, or a secret path:\n%s", out)
	}
}

func TestCheckRunNamesASiblingsBaseConflictWithoutBlocking(t *testing.T) {
	const sibling = "3333333333333333333333333333333333333333"
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	report := DedupReport{HeadSHA: testHeadSHA, MergeQueuePlan: &devmap.MergeQueuePlanReport{
		Status: "conflicts", Verified: true, HasConflicts: boolPtr(true),
		Targets: []devmap.MergeQueueTargetRisk{
			{Target: testHeadSHA, Rank: 1},
			{Target: sibling, Rank: 2, BatchIndex: 1, ConflictsWithBase: true},
		},
		BaseConflicts: []devmap.MergeQueueBaseConflict{{Target: sibling, Paths: []string{"Cargo.toml"}}},
	}}
	if report.HasBlockingCollision() {
		t.Error("a sibling's base conflict blocks this pull request")
	}
	cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, report)
	if cr.Conclusion != "success" {
		t.Errorf("conclusion = %q (%s)", cr.Conclusion, cr.Output.Title)
	}
	if !strings.Contains(cr.Output.Title, "1 sibling(s) conflict with the base, not blocking") {
		t.Errorf("title does not name the sibling's conflict: %q", cr.Output.Title)
	}
	if !strings.Contains(cr.Output.Summary, "| `333333333333` | `Cargo.toml` |") {
		t.Errorf("summary does not list the base conflict:\n%s", cr.Output.Summary)
	}
}

// A plan with a sibling nobody checked fails the check, as an unread sibling
// always did, and names the sibling.
func TestCheckRunFailsAndNamesAnUnverifiedSibling(t *testing.T) {
	const sibling = "3333333333333333333333333333333333333333"
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	const secret = "deploy/.env.production"
	report := DedupReport{HeadSHA: testHeadSHA, MergeQueuePlan: &devmap.MergeQueuePlanReport{
		Status:            "degraded",
		DegradedReason:    "not in the index, in " + secret,
		Targets:           []devmap.MergeQueueTargetRisk{{Target: testHeadSHA, Rank: 1}, {Target: sibling, Rank: 2, BatchIndex: 1, MergeUnverified: true}},
		UnverifiedTargets: []devmap.MergeQueueUnverifiedTarget{{Target: sibling}},
	}}
	if !report.HasBlockingCollision() || isDedupReportCacheable(report) {
		t.Error("an unchecked sibling must block and must not be cached as a verdict")
	}
	cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, report)
	if cr.Conclusion != "failure" || !strings.Contains(cr.Output.Summary, "- **Not checked:** `333333333333`") {
		t.Errorf("conclusion = %q, summary:\n%s", cr.Conclusion, cr.Output.Summary)
	}
	if strings.Contains(cr.Output.Title+cr.Output.Summary, secret) {
		t.Errorf("the check names a secret path: %q\n%s", cr.Output.Title, cr.Output.Summary)
	}
}

func TestHasBlockingCollisionAndCheckRunSucceedOnCleanVerifiedMergeQueuePlan(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())

	report := DedupReport{
		BaseRef:           "main",
		BaseSHA:           testBaseSHA,
		HeadSHA:           testHeadSHA,
		InspectedSiblings: 1,
		FetchedSiblings:   1,
		MergeQueuePlan: &devmap.MergeQueuePlanReport{
			Status:            "clean",
			Verified:          true,
			CSRGraphAvailable: true,
			HasConflicts:      boolPtr(false),
			TargetsRequested:  2,
			TargetsAnalyzed:   2,
			Targets: []devmap.MergeQueueTargetRisk{
				{Target: testHeadSHA, RiskScore: 5, RiskTier: "low", BlastRadius: 1, ConflictDegree: 0, BatchIndex: 0, Rank: 1},
				{Target: "3333333333333333333333333333333333333333", RiskScore: 15, RiskTier: "low", BlastRadius: 2, ConflictDegree: 0, BatchIndex: 0, Rank: 2},
			},
		},
	}

	if report.HasBlockingCollision() {
		t.Fatalf("expected HasBlockingCollision() == false for clean verified MergeQueuePlan")
	}

	cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, report)
	if cr.Conclusion != "success" {
		t.Fatalf("expected Conclusion == success for clean verified MergeQueuePlan, got %q (title=%q)", cr.Conclusion, cr.Output.Title)
	}
	if !strings.Contains(cr.Output.Title, "merge-queue: clean, verified=true, rank 1, batch 1") {
		t.Fatalf("expected Check Run title to surface clean merge-queue rank/batch metadata, got %q", cr.Output.Title)
	}
}

// A path that holds the characters which separate the paths of a message is
// withheld as a whole in the title and in the summary.
func TestCheckRunWithholdsAWholeSecretPath(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	cr := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{
		BaseRef: "main", BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, InspectedSiblings: 1, FetchedSiblings: 1,
		MergeQueuePlan: &devmap.MergeQueuePlanReport{
			Status:         "degraded",
			DegradedReason: `in "secrets/acme, prod; \"eu\" key.go"`,
		},
	})
	out := cr.Output.Title + cr.Output.Summary
	if !strings.Contains(cr.Output.Title, "secret_path") {
		t.Errorf("the title does not say that a path was withheld: %q", cr.Output.Title)
	}
	for _, part := range []string{"acme", "prod", "key.go"} {
		if strings.Contains(out, part) {
			t.Errorf("the check names %q of a secret path: %q\n%s", part, cr.Output.Title, cr.Output.Summary)
		}
	}
}
