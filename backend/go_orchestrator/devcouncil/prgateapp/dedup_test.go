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
