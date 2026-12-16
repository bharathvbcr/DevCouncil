package prgateapp

import (
	"context"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

// TestScrubbingGitHubClientScrubsPullRequestReview checks that inline review
// comments pass the same publish boundary as Check Runs: bodies are scrubbed
// even with a nil Scrubber, and a comment on a secret-bearing or invalid path
// is dropped rather than posted.
func TestScrubbingGitHubClientScrubsPullRequestReview(t *testing.T) {
	awsKey, ghpTok, antKey, _ := seededTestSecrets()
	inner := &fakeGitHub{}
	client := &ScrubbingGitHubClient{Inner: inner, Scrubber: nil}

	req := PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "review " + awsKey,
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{
			{Path: "pkg/clean/ok.go", Line: 3, Side: "RIGHT", Body: "token " + ghpTok},
			{Path: "pkg/" + antKey + "/secret.go", Line: 1, Side: "RIGHT", Body: "dropped"},
			{Path: "../escape.go", Line: 1, Side: "RIGHT", Body: "dropped"},
		},
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "tok", "acme", "widget", 7, req); err != nil {
		t.Fatalf("CreatePullRequestReview error: %v", err)
	}
	if len(inner.reviewCalls) != 1 {
		t.Fatalf("review calls = %d, want 1", len(inner.reviewCalls))
	}
	got := inner.reviewCalls[0]
	if len(got.Comments) != 1 || got.Comments[0].Path != "pkg/clean/ok.go" {
		t.Fatalf("comments = %+v, want only the clean-path comment", got.Comments)
	}
	for _, secret := range []string{awsKey, ghpTok, antKey} {
		if strings.Contains(got.Body, secret) || strings.Contains(got.Comments[0].Body, secret) {
			t.Fatalf("review leaked seeded secret %q: %+v", secret, got)
		}
	}
	if got.Event != "COMMENT" || got.CommitID != testHeadSHA {
		t.Fatalf("event/commit altered: %+v", got)
	}
}

// TestScrubbingGitHubClientReviewFailsClosed checks that a scrubbing failure
// posts no review at all.
func TestScrubbingGitHubClientReviewFailsClosed(t *testing.T) {
	inner := &fakeGitHub{}
	client := &ScrubbingGitHubClient{Inner: inner, Scrubber: &redact.Scrubber{RequireBinary: true}}
	_, err := client.CreatePullRequestReview(context.Background(), "tok", "acme", "widget", 7, PullRequestReviewRequest{
		Body:     "review",
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{{Path: "pkg/a.go", Line: 1, Body: "x"}},
	})
	if err == nil {
		t.Fatal("CreatePullRequestReview succeeded with a failing scrubber")
	}
	if len(inner.reviewCalls) != 0 {
		t.Fatalf("review posted despite scrubbing failure: %+v", inner.reviewCalls)
	}
}

// TestScrubbingGitHubClientReportsFailClosedCheckRun checks that a publish
// call made with an outcome context learns that the boundary substituted the
// fail-closed Check Run, so the caller can treat the run as degraded.
func TestScrubbingGitHubClientReportsFailClosedCheckRun(t *testing.T) {
	req := CheckRunRequest{Name: CheckRunName, HeadSHA: testHeadSHA, Status: "completed", Conclusion: "success",
		Output: CheckRunOutput{Title: "passed", Summary: "ok"}}

	ok := &ScrubbingGitHubClient{Inner: &fakeGitHub{}, Scrubber: nil}
	ctx, outcome := withEgressScrubOutcome(context.Background())
	if _, err := ok.CreateCheckRun(ctx, "tok", "acme", "widget", req); err != nil {
		t.Fatalf("CreateCheckRun error: %v", err)
	}
	if outcome.failedClosed() {
		t.Fatal("clean scrub reported as failed closed")
	}

	inner := &fakeGitHub{}
	failing := &ScrubbingGitHubClient{Inner: inner, Scrubber: &redact.Scrubber{RequireBinary: true}}
	ctx, outcome = withEgressScrubOutcome(context.Background())
	if _, err := failing.UpdateCheckRun(ctx, "tok", "acme", "widget", 5, req); err != nil {
		t.Fatalf("UpdateCheckRun error: %v", err)
	}
	if !outcome.failedClosed() {
		t.Fatal("fail-closed substitution not reported to the caller")
	}
	if len(inner.updateCalls) != 1 || inner.updateCalls[0].Conclusion != "failure" {
		t.Fatalf("published = %+v, want one failure Check Run", inner.updateCalls)
	}
}
