package prgateapp

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type fakePRGitHub struct {
	fakeGitHub
	prByKey map[string]*PullRequestBody
}

func (f *fakePRGitHub) GetPullRequest(_ context.Context, _, owner, repo string, number int) (*PullRequestBody, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	key := fmt.Sprintf("%s/%s#%d", owner, repo, number)
	if pr, ok := f.prByKey[key]; ok {
		return pr, nil
	}
	return &PullRequestBody{
		Number: number,
		State:  "open",
		Base:   GitCommitRef{SHA: testBaseSHA},
		Head:   GitCommitRef{SHA: testHeadSHA},
	}, nil
}

type fakeBatchReviewer struct {
	mu           sync.Mutex
	submitReqs   []BatchSubmitRequest
	pollReqs     []BatchPollRequest
	resumeReqs   []BatchResumeRequest
	pollByARN    map[string]BatchPollResponse
	resumeResult []BatchPollResponse
	submitErr    error
}

func (f *fakeBatchReviewer) SubmitBatch(_ context.Context, req BatchSubmitRequest) (BatchSubmitResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.submitErr != nil {
		return BatchSubmitResponse{}, f.submitErr
	}
	f.submitReqs = append(f.submitReqs, req)
	arn := fmt.Sprintf("arn:aws:bedrock:us-east-1:123456789012:model-invocation-job/%s-%d", req.JobName, len(f.submitReqs))
	accepted := make([]string, 0, len(req.Entries))
	recCount := 0
	for _, e := range req.Entries {
		accepted = append(accepted, e.PRKey()+":"+e.HeadSHA)
		recCount += e.RecordCount()
	}
	return BatchSubmitResponse{
		JobARN:      arn,
		JobName:     req.JobName,
		Model:       req.Model,
		Status:      "Submitted",
		RecordCount: recCount,
		PRCount:     len(req.Entries),
		AcceptedPRs: accepted,
	}, nil
}

func (f *fakeBatchReviewer) PollBatch(_ context.Context, req BatchPollRequest) (BatchPollResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.pollReqs = append(f.pollReqs, req)
	if resp, ok := f.pollByARN[req.JobARN]; ok {
		return resp, nil
	}
	return BatchPollResponse{JobARN: req.JobARN, Status: "InProgress", Done: false}, nil
}

func (f *fakeBatchReviewer) ResumePending(_ context.Context, req BatchResumeRequest) ([]BatchPollResponse, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.resumeReqs = append(f.resumeReqs, req)
	return append([]BatchPollResponse(nil), f.resumeResult...), nil
}

type fakeFlexReviewer struct {
	mu    sync.Mutex
	calls []FlexReviewRequest
	res   AgenticReviewResult
	err   error
}

func (f *fakeFlexReviewer) ReviewPRFlex(_ context.Context, req FlexReviewRequest) (AgenticReviewResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.res, f.err
}

func makeSignedReviewResult(t *testing.T, headSHA, tier string, settledNano int64) AgenticReviewResult {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	rec := dc.ReviewRecord{
		Schema:                dc.ReviewRecordSchema,
		TaskID:                "pr-review",
		AcceptanceCriterionID: "pr-multi-persona-review",
		SubjectHash:           "commit-sha256:" + strings.Repeat("a", 64),
		CriterionSHA256:       strings.Repeat("b", 64),
		Harness:               "manvi-serve-" + tier,
		Rubric: dc.ReviewRubric{
			Path:   ".devcouncil/pr_review_rubric.md",
			SHA256: strings.Repeat("c", 64),
		},
		Isolation: dc.ReviewIsolation{
			Probe:  dc.IsolationPassed,
			Detail: "isolated",
		},
		Reviewers: []dc.ReviewerRun{
			{ID: "sec-1", Persona: "security-auditor", Model: DefaultBatchModel, Status: dc.ReviewerCompleted},
			{ID: "cor-1", Persona: "correctness-reviewer", Model: DefaultBatchModel, Status: dc.ReviewerCompleted},
		},
	}
	if err := rec.Sign("test-signer", priv); err != nil {
		t.Fatal(err)
	}
	return AgenticReviewResult{
		OK:               true,
		ReviewRecord:     rec,
		SigningPublicKey: base64.StdEncoding.EncodeToString(pub),
		Summary:          "All independent reviewers passed.",
		ReviewedHeadSHA:  headSHA,
		Budget: ReviewBudgetSummary{
			CeilingNanoUSD: 1_000_000_000,
			SettledNanoUSD: settledNano,
			SettledCalls:   2,
			InputTokens:    1200,
			OutputTokens:   300,
			InferenceTier:  tier,
		},
	}
}

func TestBatchRecordIDFormatAndParse(t *testing.T) {
	recID, err := FormatBatchRecordID("acme", "widget", 77, testHeadSHA, "security-auditor-1")
	if err != nil {
		t.Fatalf("FormatBatchRecordID: %v", err)
	}
	want := "acme/widget#77:" + testHeadSHA + ":security-auditor-1"
	if recID != want {
		t.Fatalf("got %q, want %q", recID, want)
	}
	parsed, err := ParseBatchRecordID(recID)
	if err != nil {
		t.Fatalf("ParseBatchRecordID: %v", err)
	}
	if parsed.Owner != "acme" || parsed.Repo != "widget" || parsed.PullNumber != 77 || parsed.HeadSHA != testHeadSHA || parsed.PersonaID != "security-auditor-1" {
		t.Fatalf("unexpected parsed key: %+v", parsed)
	}
}

func TestBatchAggregatorCoalescesByThresholdTimerAndIsolatesTenants(t *testing.T) {
	stateDir := t.TempDir()
	now := time.Date(2026, 12, 13, 12, 0, 0, 0, time.UTC)
	reviewer := &fakeBatchReviewer{}
	gh := &fakePRGitHub{}

	agg, err := NewBatchAggregator(BatchAggregatorConfig{
		StateDir:      stateDir,
		FlushInterval: 2 * time.Minute,
		MaxRecords:    4, // 2 PRs x 2 personas = 4 records -> triggers threshold flush
		Bucket:        "devcouncil-batch",
		RoleARN:       "arn:aws:iam::123456789012:role/BedrockBatchRole",
		GitHub:        gh,
		Reviewer:      reviewer,
		Now:           func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("NewBatchAggregator: %v", err)
	}

	// Enqueue 1st public PR (2 records < 4): buffered, not flushed yet.
	flushed, err := agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner:          "oss",
		Repo:           "repo-a",
		PullNumber:     1,
		BaseSHA:        testBaseSHA,
		HeadSHA:        testHeadSHA,
		InstallationID: 100,
		CheckRunID:     101,
		Model:          DefaultBatchModel,
	})
	if err != nil || flushed {
		t.Fatalf("first enqueue: flushed=%v err=%v, want false/nil", flushed, err)
	}
	if agg.PendingCount() != 1 {
		t.Fatalf("pending = %d, want 1", agg.PendingCount())
	}

	// Enqueue 2nd public PR targeting same model (2+2 = 4 records): flushes both into ONE job!
	flushed, err = agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner:          "oss",
		Repo:           "repo-b",
		PullNumber:     2,
		BaseSHA:        testBaseSHA,
		HeadSHA:        strings.Repeat("3", 40),
		InstallationID: 100,
		CheckRunID:     102,
		Model:          DefaultBatchModel,
	})
	if err != nil || !flushed {
		t.Fatalf("second enqueue should trigger threshold flush: flushed=%v err=%v", flushed, err)
	}
	if len(reviewer.submitReqs) != 1 {
		t.Fatalf("expected 1 coalesced SubmitBatch call, got %d", len(reviewer.submitReqs))
	}
	if len(reviewer.submitReqs[0].Entries) != 2 {
		t.Fatalf("expected 2 PR entries in coalesced job, got %d", len(reviewer.submitReqs[0].Entries))
	}

	// Enqueue two private PRs from DIFFERENT organizations (distinct billing scopes / S3 prefixes).
	_, err = agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner:          "org-alpha",
		Repo:           "secret-a",
		PullNumber:     10,
		BaseSHA:        testBaseSHA,
		HeadSHA:        strings.Repeat("4", 40),
		InstallationID: 201,
		Private:        true,
		Model:          DefaultBatchModel,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner:          "org-beta",
		Repo:           "secret-b",
		PullNumber:     11,
		BaseSHA:        testBaseSHA,
		HeadSHA:        strings.Repeat("5", 40),
		InstallationID: 202,
		Private:        true,
		Model:          DefaultBatchModel,
	})
	if err != nil {
		t.Fatal(err)
	}
	// They must NOT coalesce together even though total records = 4!
	if len(reviewer.submitReqs) != 1 {
		t.Fatalf("private orgs must never mix into one batch job (got %d submits)", len(reviewer.submitReqs))
	}

	// Advance clock past FlushInterval -> timer flush submits TWO separate tenant-isolated jobs!
	now = now.Add(3 * time.Minute)
	jobs, err := agg.FlushDue(context.Background())
	if err != nil {
		t.Fatalf("FlushDue: %v", err)
	}
	if len(jobs) != 2 {
		t.Fatalf("expected 2 tenant-isolated jobs on timer flush, got %d", len(jobs))
	}
	if reviewer.submitReqs[1].Batch.InputPrefix == reviewer.submitReqs[2].Batch.InputPrefix {
		t.Fatalf("expected distinct S3 prefixes per private tenant, both got %q", reviewer.submitReqs[1].Batch.InputPrefix)
	}
}

func TestBatchAggregatorDemultiplexesPartialCompletionAndFailsClosed(t *testing.T) {
	stateDir := t.TempDir()
	reviewer := &fakeBatchReviewer{pollByARN: map[string]BatchPollResponse{}}
	gh := &fakePRGitHub{}

	agg, err := NewBatchAggregator(BatchAggregatorConfig{
		StateDir:      stateDir,
		FlushInterval: time.Minute,
		MaxRecords:    4,
		Bucket:        "devcouncil-batch",
		RoleARN:       "arn:aws:iam::123456789012:role/BedrockBatchRole",
		GitHub:        gh,
		Reviewer:      reviewer,
	})
	if err != nil {
		t.Fatal(err)
	}

	sha1 := strings.Repeat("a", 40)
	sha2 := strings.Repeat("b", 40)
	_, err = agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner: "acme", Repo: "ok-repo", PullNumber: 1,
		BaseSHA: testBaseSHA, HeadSHA: sha1, InstallationID: 777, CheckRunID: 501,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = agg.Enqueue(context.Background(), BatchQueueEntry{
		Owner: "acme", Repo: "bad-repo", PullNumber: 2,
		BaseSHA: testBaseSHA, HeadSHA: sha2, InstallationID: 777, CheckRunID: 502,
	})
	if err != nil {
		t.Fatal(err)
	}

	if agg.ActiveJobCount() != 1 {
		t.Fatalf("expected 1 active job, got %d", agg.ActiveJobCount())
	}
	var jobARN string
	for arn := range agg.activeJobs {
		jobARN = arn
	}

	okRes := makeSignedReviewResult(t, sha1, "batch", 4200)
	reviewer.pollByARN[jobARN] = BatchPollResponse{
		JobARN: jobARN,
		Status: "PartiallyCompleted",
		Done:   true,
		PRResults: []PRBatchOutcome{
			{Repository: "acme/ok-repo", PullNumber: 1, HeadSHA: sha1, OK: true, Result: &okRes},
			{Repository: "acme/bad-repo", PullNumber: 2, HeadSHA: sha2, OK: false, Error: "malformed persona response"},
		},
	}

	completed, err := agg.PollActiveJobs(context.Background())
	if err != nil || completed != 1 {
		t.Fatalf("PollActiveJobs: completed=%d err=%v", completed, err)
	}
	if agg.ActiveJobCount() != 0 {
		t.Fatalf("expected 0 active jobs after completion, got %d", agg.ActiveJobCount())
	}

	// Fresh installation tokens minted for each PR and Check Runs updated via UpdateCheckRun.
	if gh.tokenCalls != 2 {
		t.Fatalf("expected 2 fresh CreateInstallationToken calls, got %d", gh.tokenCalls)
	}
	updates := gh.finalCheckRuns()
	if len(updates) != 2 {
		t.Fatalf("expected 2 UpdateCheckRun calls, got %d", len(updates))
	}
	if updates[0].HeadSHA != sha1 || updates[0].Conclusion != "success" || !strings.Contains(updates[0].Output.Summary, okRes.ReviewRecord.Signature) {
		t.Fatalf("PR1 check run mismatch: %+v", updates[0])
	}
	if updates[1].HeadSHA != sha2 || updates[1].Conclusion != "failure" {
		t.Fatalf("PR2 failing check run MUST conclude as failure (never neutral), got: %+v", updates[1])
	}
}

func TestBatchAggregatorCrashRecoveryRestoresQueueAndActiveJobs(t *testing.T) {
	stateDir := t.TempDir()
	reviewer1 := &fakeBatchReviewer{}
	gh := &fakePRGitHub{}

	agg1, err := NewBatchAggregator(BatchAggregatorConfig{
		StateDir:      stateDir,
		FlushInterval: time.Hour,
		MaxRecords:    10,
		Bucket:        "devcouncil-batch",
		RoleARN:       "arn:aws:iam::123456789012:role/BedrockBatchRole",
		GitHub:        gh,
		Reviewer:      reviewer1,
	})
	if err != nil {
		t.Fatal(err)
	}

	sha1 := strings.Repeat("1", 40)
	sha2 := strings.Repeat("2", 40)
	// Enqueue PR1 and flush it into an active Bedrock Batch job.
	_, err = agg1.Enqueue(context.Background(), BatchQueueEntry{
		Owner: "acme", Repo: "active", PullNumber: 1,
		BaseSHA: testBaseSHA, HeadSHA: sha1, InstallationID: 777, CheckRunID: 601,
	})
	if err != nil {
		t.Fatal(err)
	}
	jobs, err := agg1.FlushAll(context.Background())
	if err != nil || len(jobs) != 1 {
		t.Fatalf("FlushAll: jobs=%d err=%v", len(jobs), err)
	}
	// Enqueue PR2 and leave it unflushed in queue.json before simulated crash.
	_, err = agg1.Enqueue(context.Background(), BatchQueueEntry{
		Owner: "acme", Repo: "queued", PullNumber: 2,
		BaseSHA: testBaseSHA, HeadSHA: sha2, InstallationID: 777, CheckRunID: 602,
	})
	if err != nil {
		t.Fatal(err)
	}

	// Simulate process restart: new BatchAggregator instance reading same StateDir.
	okRes := makeSignedReviewResult(t, sha1, "batch", 3100)
	reviewer2 := &fakeBatchReviewer{
		resumeResult: []BatchPollResponse{
			{
				JobARN: jobs[0].JobARN,
				Status: "Completed",
				Done:   true,
				PRResults: []PRBatchOutcome{
					{Repository: "acme/active", PullNumber: 1, HeadSHA: sha1, OK: true, Result: &okRes},
				},
			},
		},
	}
	agg2, err := NewBatchAggregator(BatchAggregatorConfig{
		StateDir:      stateDir,
		FlushInterval: time.Hour,
		MaxRecords:    10,
		Bucket:        "devcouncil-batch",
		RoleARN:       "arn:aws:iam::123456789012:role/BedrockBatchRole",
		GitHub:        gh,
		Reviewer:      reviewer2,
	})
	if err != nil {
		t.Fatalf("restart NewBatchAggregator: %v", err)
	}
	if agg2.PendingCount() != 1 || agg2.ActiveJobCount() != 1 {
		t.Fatalf("expected 1 restored pending entry and 1 active job, got pending=%d active=%d", agg2.PendingCount(), agg2.ActiveJobCount())
	}

	resumedCount, err := agg2.ResumePending(context.Background())
	if err != nil || resumedCount != 1 {
		t.Fatalf("ResumePending: resumed=%d err=%v", resumedCount, err)
	}
	if agg2.ActiveJobCount() != 0 {
		t.Fatalf("expected active job cleared after ResumePending, got %d", agg2.ActiveJobCount())
	}
	updates := gh.finalCheckRuns()
	if len(updates) != 1 || updates[0].HeadSHA != sha1 || updates[0].Conclusion != "success" {
		t.Fatalf("unexpected Check Run after ResumePending: %+v", updates)
	}
}

func TestIssueCommentSlashReviewFlexFallbackAndSupersession(t *testing.T) {
	stateDir := t.TempDir()
	batchRev := &fakeBatchReviewer{pollByARN: map[string]BatchPollResponse{}}
	flexRes := makeSignedReviewResult(t, testHeadSHA, "flex", 7500)
	flexRev := &fakeFlexReviewer{res: flexRes}
	gh := &fakePRGitHub{}
	runner := &fakeRunner{report: prgate.Report{Outcome: prgate.OutcomeSuccess}}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: true, Tier: "pro"}}

	agg, err := NewBatchAggregator(BatchAggregatorConfig{
		StateDir:      stateDir,
		FlushInterval: time.Hour,
		MaxRecords:    10,
		Bucket:        "devcouncil-batch",
		RoleARN:       "arn:aws:iam::123456789012:role/BedrockBatchRole",
		GitHub:        gh,
		Reviewer:      batchRev,
	})
	if err != nil {
		t.Fatal(err)
	}

	srv := NewServer(ServerConfig{
		WebhookSecret:      testSecret,
		GitHub:             gh,
		Entitlements:       ent,
		Runner:             runner,
		BatchAggregator:    agg,
		FlexReviewer:       flexRev,
		WorkerCount:        2,
		QueueCapacity:      16,
		RateLimitPerMinute: 10,
	})
	defer srv.Shutdown(context.Background())

	// 1. Open PR webhook buffers entry in batch aggregator (no final check run yet).
	prBody := makePRPayload(t, true, "private")
	rec := postWebhook(srv.Handler(), prBody, ComputeWebhookSignature(testSecret, prBody), "deliv-pr-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("pull_request status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatal(err)
	}
	if agg.PendingCount() != 1 {
		t.Fatalf("expected PR queued in batch aggregator, pending=%d", agg.PendingCount())
	}

	// 2. Unauthorized commenter's `/review` is ignored (does NOT trigger flex review).
	unauthPayload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 42, State: "open", PullRequest: &IssuePRRef{URL: "https://api.github.com/repos/acme/widget/pulls/42"}},
		Comment: CommentBody{
			ID: 1, Body: "/review", AuthorAssociation: "NONE",
			User: CommentUser{ID: 55, Login: "outsider"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Private: true, Visibility: "private",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	})
	recUnauth := postWebhook(srv.Handler(), unauthPayload, ComputeWebhookSignature(testSecret, unauthPayload), "deliv-unauth-1", "issue_comment")
	if recUnauth.Code != http.StatusOK || !strings.Contains(recUnauth.Body.String(), "ignored_unauthorized") {
		t.Fatalf("expected unauthorized comment ignored, got %d %s", recUnauth.Code, recUnauth.Body.String())
	}
	if agg.PendingCount() != 1 {
		t.Fatalf("unauthorized /review must not dequeue pending batch entry")
	}

	// 3. Authorized COLLABORATOR `/review` bypasses batch, dequeues pending entry, and runs flex immediately.
	authPayload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 42, State: "open", PullRequest: &IssuePRRef{URL: "https://api.github.com/repos/acme/widget/pulls/42"}},
		Comment: CommentBody{
			ID: 2, Body: "/review", AuthorAssociation: "COLLABORATOR",
			User: CommentUser{ID: 77, Login: "alice"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Private: true, Visibility: "private",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	})
	recAuth := postWebhook(srv.Handler(), authPayload, ComputeWebhookSignature(testSecret, authPayload), "deliv-auth-1", "issue_comment")
	if recAuth.Code != http.StatusAccepted {
		t.Fatalf("authorized /review status = %d, want 202 (%s)", recAuth.Code, recAuth.Body.String())
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatal(err)
	}

	if agg.PendingCount() != 0 {
		t.Fatalf("expected /review to dequeue pending batch entry, pending=%d", agg.PendingCount())
	}
	if !agg.IsSuperseded("acme", "widget", 42, testHeadSHA) {
		t.Fatalf("expected PR head SHA to be marked superseded after /review")
	}
	if len(flexRev.calls) != 1 {
		t.Fatalf("expected 1 synchronous FlexReviewer call, got %d", len(flexRev.calls))
	}
	// Verify private-repo entitlement was checked for /review as well.
	if len(ent.calls) < 2 {
		t.Fatalf("expected private-repo entitlement check on both PR open and /review, got %d", len(ent.calls))
	}
	updates := gh.finalCheckRuns()
	if len(updates) != 1 || updates[0].Conclusion != "success" || !strings.Contains(updates[0].Output.Summary, "flex") {
		t.Fatalf("expected 1 flex Check Run update, got %+v", updates)
	}

	// 4. Even if an already-in-flight batch job completes later for the superseded head SHA,
	// it must NOT post a duplicate Check Run.
	staleARN := "arn:aws:bedrock:us-east-1:123456789012:model-invocation-job/stale-1"
	agg.mu.Lock()
	agg.activeJobs[staleARN] = ActiveBatchJob{
		JobARN: staleARN,
		Entries: []BatchQueueEntry{
			{Owner: "acme", Repo: "widget", PullNumber: 42, BaseSHA: testBaseSHA, HeadSHA: testHeadSHA, InstallationID: 777, CheckRunID: 101},
		},
	}
	agg.mu.Unlock()
	batchRev.pollByARN[staleARN] = BatchPollResponse{
		JobARN: staleARN,
		Status: "Completed",
		Done:   true,
		PRResults: []PRBatchOutcome{
			{Repository: "acme/widget", PullNumber: 42, HeadSHA: testHeadSHA, OK: true, Result: &flexRes},
		},
	}
	if _, err := agg.PollActiveJobs(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(gh.finalCheckRuns()) != 1 {
		t.Fatalf("superseded batch job must not post duplicate Check Run, got %d updates", len(gh.finalCheckRuns()))
	}
}

func TestSlashReviewRespectsRateLimitAndPrivateEntitlementDenial(t *testing.T) {
	gh := &fakePRGitHub{}
	flexRev := &fakeFlexReviewer{res: makeSignedReviewResult(t, testHeadSHA, "flex", 1000)}
	ent := &fakeEntitlement{result: EntitlementResult{Allowed: false, TierRequired: true, ReasonCode: "tier_required"}}

	srv := NewServer(ServerConfig{
		WebhookSecret:      testSecret,
		GitHub:             gh,
		Entitlements:       ent,
		FlexReviewer:       flexRev,
		WorkerCount:        1,
		QueueCapacity:      8,
		RateLimitPerMinute: 1,
	})
	defer srv.Shutdown(context.Background())

	payload, _ := json.Marshal(IssueCommentEvent{
		Action: "created",
		Issue:  IssueBody{Number: 5, State: "open", PullRequest: &IssuePRRef{URL: "https://api.github.com/repos/acme/priv/pulls/5"}},
		Comment: CommentBody{
			ID: 10, Body: "/review", AuthorAssociation: "MEMBER",
			User: CommentUser{ID: 88, Login: "bob"},
		},
		Repository: RepositoryBody{
			ID: 99, Name: "priv", FullName: "acme/priv", Private: true, Visibility: "private",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	})

	// 1st delivery accepted -> denied by private entitlement -> FlexReviewer NOT called.
	rec1 := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "rl-1", "issue_comment")
	if rec1.Code != http.StatusAccepted {
		t.Fatalf("first /review status = %d, want 202", rec1.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(flexRev.calls) != 0 {
		t.Fatalf("unentitled private repo must not invoke FlexReviewer")
	}
	updates := gh.finalCheckRuns()
	if len(updates) != 1 || updates[0].Conclusion != "action_required" {
		t.Fatalf("expected action_required for unentitled private repo, got %+v", updates)
	}

	// 2nd immediate delivery hits KeyedRateLimiter -> 429 Too Many Requests.
	rec2 := postWebhook(srv.Handler(), payload, ComputeWebhookSignature(testSecret, payload), "rl-2", "issue_comment")
	if rec2.Code != http.StatusTooManyRequests {
		t.Fatalf("second /review should be rate-limited (429), got %d", rec2.Code)
	}
}
