package prgateapp

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
)

const testReviewDiff = `diff --git a/pkg/service.go b/pkg/service.go
--- a/pkg/service.go
+++ b/pkg/service.go
@@ -1,3 +1,5 @@
 package pkg
 
 func Lookup(items []string, idx int) string {
+	return items[idx]
 }
`

type recordingGitHub struct {
	mu            sync.Mutex
	tokenSeq      int
	tokensMinted  []string
	checkCreates  []CheckRunRequest
	checkUpdates  []CheckRunRequest
	reviewsPosted []PullRequestReviewRequest
	stickyUpdates []string
	issueComments []string
	diffToReturn  string
	prBaseSHA     string
	prHeadSHA     string
}

func (g *recordingGitHub) CreateInstallationToken(_ context.Context, _ int64, _ string) (string, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.tokenSeq++
	tok := "ghs_short_lived_token_" + string(rune('0'+g.tokenSeq))
	g.tokensMinted = append(g.tokensMinted, tok)
	return tok, nil
}

func (g *recordingGitHub) CreateCheckRun(_ context.Context, _, _, _ string, req CheckRunRequest) (*CheckRunResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.checkCreates = append(g.checkCreates, req)
	return &CheckRunResponse{ID: int64(len(g.checkCreates))}, nil
}

func (g *recordingGitHub) UpdateCheckRun(_ context.Context, _, _, _ string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.checkUpdates = append(g.checkUpdates, req)
	return &CheckRunResponse{ID: id}, nil
}

func (g *recordingGitHub) CreatePullRequestReview(_ context.Context, _, _, _ string, _ int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.reviewsPosted = append(g.reviewsPosted, req)
	return &PullRequestReviewResponse{ID: int64(len(g.reviewsPosted)), State: "COMMENTED"}, nil
}

func (g *recordingGitHub) UpsertStickyComment(_ context.Context, _, _, _ string, _ int, _, body string) (*IssueCommentResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.stickyUpdates = append(g.stickyUpdates, body)
	return &IssueCommentResponse{ID: 9001, Body: body}, nil
}

func (g *recordingGitHub) CreateIssueComment(_ context.Context, _, _, _ string, _ int, body string) (*IssueCommentResponse, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	g.issueComments = append(g.issueComments, body)
	return &IssueCommentResponse{ID: int64(8000 + len(g.issueComments)), Body: body}, nil
}

func (g *recordingGitHub) GetPullRequest(_ context.Context, _, _, _ string, pullNumber int) (*PullRequestDetails, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	base := g.prBaseSHA
	if base == "" {
		base = testBaseSHA
	}
	head := g.prHeadSHA
	if head == "" {
		head = testHeadSHA
	}
	return &PullRequestDetails{
		Number: pullNumber,
		State:  "open",
		Base:   GitCommitRef{SHA: base},
		Head:   GitCommitRef{SHA: head},
	}, nil
}

func (g *recordingGitHub) GetPullRequestDiff(_ context.Context, _, _, _ string, _ int) (string, error) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.diffToReturn != "" {
		return g.diffToReturn, nil
	}
	return testReviewDiff, nil
}

func (g *recordingGitHub) ListOpenPullRequests(_ context.Context, _, _, _, _ string, _ int) ([]OpenPullRequest, error) {
	return nil, nil
}

func (g *recordingGitHub) ListPullRequestFiles(_ context.Context, _, _, _ string, _ int, _ int) ([]PullRequestFile, error) {
	return nil, nil
}

type fakeReviewRouter struct {
	mu           sync.Mutex
	batchSeq     int
	batchStates  map[string]modelrouter.BatchJobState
	batchOutcome map[string]*modelrouter.ReviewOutcome
	flexCalls    []modelrouter.InteractiveRequest
	flexOutcome  *modelrouter.ReviewOutcome
}

func newFakeReviewRouter() *fakeReviewRouter {
	return &fakeReviewRouter{
		batchStates:  make(map[string]modelrouter.BatchJobState),
		batchOutcome: make(map[string]*modelrouter.ReviewOutcome),
	}
}

func (r *fakeReviewRouter) SubmitBatch(_ context.Context, req modelrouter.ReviewRequest) (modelrouter.BatchSubmission, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.batchSeq++
	id := "bedrock-batch-" + req.JobID
	if _, exists := r.batchStates[id]; !exists {
		r.batchStates[id] = modelrouter.BatchStateInProgress
	}
	return modelrouter.BatchSubmission{
		BatchJobID:  id,
		ManifestURI: "s3://bucket/inputs/" + req.JobID + ".jsonl",
		OutputURI:   "s3://bucket/outputs/" + req.JobID + ".jsonl.out",
		ModelID:     modelrouter.DefaultBatchModelID,
		Personas:    modelrouter.DefaultPersonas(modelrouter.DefaultBatchModelID),
	}, nil
}

func (r *fakeReviewRouter) CheckBatch(_ context.Context, sub modelrouter.BatchSubmission) (modelrouter.BatchStatus, *modelrouter.ReviewOutcome, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	st := r.batchStates[sub.BatchJobID]
	if st == "" {
		st = modelrouter.BatchStateInProgress
	}
	if st != modelrouter.BatchStateCompleted {
		return modelrouter.BatchStatus{BatchJobID: sub.BatchJobID, State: st}, nil, nil
	}
	out := r.batchOutcome[sub.BatchJobID]
	return modelrouter.BatchStatus{BatchJobID: sub.BatchJobID, State: st, OutputURI: sub.OutputURI}, out, nil
}

func (r *fakeReviewRouter) CompleteBatch(batchJobID string, out *modelrouter.ReviewOutcome) {
	r.mu.Lock()
	defer r.mu.Unlock()
	out.BatchJobID = batchJobID
	r.batchOutcome[batchJobID] = out
	r.batchStates[batchJobID] = modelrouter.BatchStateCompleted
}

func (r *fakeReviewRouter) RunInteractive(_ context.Context, req modelrouter.InteractiveRequest) (*modelrouter.ReviewOutcome, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.flexCalls = append(r.flexCalls, req)
	if r.flexOutcome != nil {
		return r.flexOutcome, nil
	}
	return &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneFlex,
		Summary: "Flex answer for /" + req.Command,
		Answer:  "Flex answer for /" + req.Command,
		Reviewers: []dc.ReviewerRun{
			{ID: "flex-1", Persona: "interactive_" + req.Command, Model: modelrouter.DefaultFlexModelID, Status: dc.ReviewerCompleted},
		},
	}, nil
}

func waitForJobState(t *testing.T, store ReviewJobStore, jobID string, want ReviewJobState) ReviewJob {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		j, ok, err := store.GetJob(jobID)
		if err == nil && ok && j.State == want {
			return j
		}
		time.Sleep(15 * time.Millisecond)
	}
	j, _, _ := store.GetJob(jobID)
	t.Fatalf("timed out waiting for job %s to reach %s (current state=%s, err=%q)", jobID, want, j.State, j.Error)
	return ReviewJob{}
}

func makePRPayloadWithActionAndHead(t *testing.T, action, headSHA string) []byte {
	t.Helper()
	ev := PullRequestEvent{
		Action: action,
		Number: 42,
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA},
			Head:   GitCommitRef{SHA: headSHA},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal pr payload: %v", err)
	}
	return b
}

func TestRestartRecoveryOfInFlightBedrockBatchJob(t *testing.T) {
	storeDir := t.TempDir()
	store1, err := NewFileJobStore(storeDir)
	if err != nil {
		t.Fatalf("NewFileJobStore 1: %v", err)
	}

	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("ed25519.GenerateKey: %v", err)
	}
	gh1 := &recordingGitHub{}
	router := newFakeReviewRouter()
	runner := &fakeRunner{report: passingReport()}

	srv1 := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh1,
		Runner:            runner,
		ReviewStore:       store1,
		ReviewRouter:      router,
		ReviewSignerKeyID: "svc-key-1",
		ReviewSignerKey:   priv,
		BatchPollInterval: 20 * time.Millisecond,
	})

	body := makePRPayloadWithActionAndHead(t, "opened", testHeadSHA)
	rec := postWebhook(srv1.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-restart-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d (%s)", rec.Code, rec.Body.String())
	}
	var respBody map[string]any
	_ = json.Unmarshal(rec.Body.Bytes(), &respBody)
	jobID, _ := respBody["review_job_id"].(string)
	if jobID == "" {
		t.Fatalf("expected review_job_id in 202 response, got %+v", respBody)
	}

	// Wait for static prgate Check Run to complete independently.
	waitIdle(t, srv1)
	gh1.mu.Lock()
	if len(gh1.checkUpdates) != 1 || gh1.checkUpdates[0].Conclusion != "success" {
		t.Fatalf("expected independent static pr-gate check run success, got %+v", gh1.checkUpdates)
	}
	gh1.mu.Unlock()

	// Wait for batch job to be submitted and persisted.
	submitted := waitForJobState(t, store1, jobID, JobStateBatchSubmitted)

	// CRITICAL GUARDRAIL: durable store must NEVER contain GitHub installation tokens.
	rawState, err := os.ReadFile(filepath.Join(storeDir, "state.json"))
	if err != nil {
		t.Fatalf("read state.json: %v", err)
	}
	if strings.Contains(string(rawState), "ghs_") {
		t.Fatalf("durable store leaked GitHub installation token: %s", string(rawState))
	}

	// Simulate worker process restart while Bedrock batch job is still in flight.
	if err := srv1.Shutdown(context.Background()); err != nil {
		t.Fatalf("srv1.Shutdown: %v", err)
	}

	// Bedrock batch finishes while worker was restarting, with a finding + inline
	// suggestion + an embedded secret that MUST be redacted fail-closed.
	router.CompleteBatch(submitted.BatchJobID, &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneBatch,
		Summary: "Found bounds issue (leaked token ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD)",
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security_auditor", Model: modelrouter.DefaultBatchModelID, Status: dc.ReviewerCompleted},
			{ID: "r2", Persona: "correctness_reviewer", Model: modelrouter.DefaultBatchModelID, Status: dc.ReviewerCompleted},
		},
		Findings: []modelrouter.PersonaFinding{
			{
				Persona:    "correctness_reviewer",
				Severity:   dc.SeverityBlocker,
				Path:       "pkg/service.go",
				Line:       4,
				Title:      "Unchecked slice index",
				Body:       "Guard idx against len(items).",
				Suggestion: "if idx < 0 || idx >= len(items) { return \"\" }\nreturn items[idx]",
			},
		},
	})

	// Start a fresh Server + FileJobStore against the same storeDir.
	store2, err := NewFileJobStore(storeDir)
	if err != nil {
		t.Fatalf("NewFileJobStore 2: %v", err)
	}
	gh2 := &recordingGitHub{}
	srv2 := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh2,
		Runner:            runner,
		ReviewStore:       store2,
		ReviewRouter:      router,
		ReviewSignerKeyID: "svc-key-1",
		ReviewSignerKey:   priv,
		BatchPollInterval: 20 * time.Millisecond,
	})
	defer srv2.Shutdown(context.Background())

	// Worker 2 must recover the job and complete it.
	waitForJobState(t, store2, jobID, JobStateCompleted)

	gh2.mu.Lock()
	defer gh2.mu.Unlock()
	if len(gh2.tokensMinted) == 0 {
		t.Fatal("expected worker 2 to mint a fresh short-lived installation token")
	}
	if len(gh2.reviewsPosted) != 1 {
		t.Fatalf("expected 1 final PR review posted after recovery, got %d", len(gh2.reviewsPosted))
	}
	rev := gh2.reviewsPosted[0]
	if rev.Event != "REQUEST_CHANGES" || len(rev.Comments) != 1 || !strings.Contains(rev.Comments[0].Body, "```suggestion\n") {
		t.Fatalf("unexpected posted PR review: %+v", rev)
	}
	if strings.Contains(rev.Body, "ghp_1234567890") {
		t.Fatalf("secret leaked into posted PR review body: %s", rev.Body)
	}

	// Verify persisted Ed25519-signed dc.PRReviewRecord.
	signedRec, ok, err := store2.GetPRReviewRecord(jobID)
	if err != nil || !ok {
		t.Fatalf("expected persisted PRReviewRecord for %s: ok=%v err=%v", jobID, ok, err)
	}
	trusted := dc.NewReviewSigners(map[string]ed25519.PublicKey{"svc-key-1": pub})
	if err := signedRec.VerifySignature(trusted); err != nil {
		t.Fatalf("persisted PRReviewRecord failed Ed25519 verification: %v", err)
	}
}

func TestSynchronizeSupersedesInFlightBatchJobAndSuppressesStaleReview(t *testing.T) {
	store, err := NewFileJobStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewFileJobStore: %v", err)
	}
	_, priv, _ := ed25519.GenerateKey(nil)
	gh := &recordingGitHub{}
	router := newFakeReviewRouter()

	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Runner:            &fakeRunner{report: passingReport()},
		ReviewStore:       store,
		ReviewRouter:      router,
		ReviewSignerKeyID: "svc-key-1",
		ReviewSignerKey:   priv,
		BatchPollInterval: 20 * time.Millisecond,
	})
	defer srv.Shutdown(context.Background())

	head1 := strings.Repeat("a", 40)
	head2 := strings.Repeat("b", 40)

	// 1. Open PR at head1.
	body1 := makePRPayloadWithActionAndHead(t, "opened", head1)
	rec1 := postWebhook(srv.Handler(), body1, ComputeWebhookSignature(testSecret, body1), "deliv-sync-1", "pull_request")
	var r1 map[string]any
	_ = json.Unmarshal(rec1.Body.Bytes(), &r1)
	job1ID := r1["review_job_id"].(string)

	sub1 := waitForJobState(t, store, job1ID, JobStateBatchSubmitted)

	// 2. Developer pushes new commit (synchronize) at head2 while head1 is in flight.
	body2 := makePRPayloadWithActionAndHead(t, "synchronize", head2)
	rec2 := postWebhook(srv.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-sync-2", "pull_request")
	var r2 map[string]any
	_ = json.Unmarshal(rec2.Body.Bytes(), &r2)
	job2ID := r2["review_job_id"].(string)

	// Job 1 MUST immediately be marked superseded.
	waitForJobState(t, store, job1ID, JobStateSuperseded)
	sub2 := waitForJobState(t, store, job2ID, JobStateBatchSubmitted)

	// 3. Complete both batches; ONLY head2 may post a PR review.
	router.CompleteBatch(sub1.BatchJobID, &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneBatch,
		Summary: "STALE REVIEW FOR HEAD1",
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security_auditor", Model: modelrouter.DefaultBatchModelID, Status: dc.ReviewerCompleted},
		},
	})
	router.CompleteBatch(sub2.BatchJobID, &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneBatch,
		Summary: "FRESH REVIEW FOR HEAD2",
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security_auditor", Model: modelrouter.DefaultBatchModelID, Status: dc.ReviewerCompleted},
		},
	})

	waitForJobState(t, store, job2ID, JobStateCompleted)

	gh.mu.Lock()
	defer gh.mu.Unlock()
	if len(gh.reviewsPosted) != 1 {
		t.Fatalf("expected exactly 1 PR review posted (for head2), got %d: %+v", len(gh.reviewsPosted), gh.reviewsPosted)
	}
	if gh.reviewsPosted[0].CommitID != head2 || strings.Contains(gh.reviewsPosted[0].Body, "HEAD1") {
		t.Fatalf("stale review for head1 was not suppressed: %+v", gh.reviewsPosted[0])
	}
}

func TestInteractiveSlashCommandsRouteToFlexLaneImmediately(t *testing.T) {
	store, err := NewFileJobStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewFileJobStore: %v", err)
	}
	pub, priv, _ := ed25519.GenerateKey(nil)
	gh := &recordingGitHub{}
	router := newFakeReviewRouter()
	router.flexOutcome = &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneFlex,
		Summary: "Flex improvement found",
		Answer:  "Consider adding a bounds check before indexing.",
		Reviewers: []dc.ReviewerRun{
			{ID: "flex-r1", Persona: "interactive_improve", Model: modelrouter.DefaultFlexModelID, Status: dc.ReviewerCompleted},
		},
		Findings: []modelrouter.PersonaFinding{
			{
				Persona:    "interactive_improve",
				Severity:   dc.SeverityMajor,
				Path:       "pkg/service.go",
				Line:       4,
				Title:      "Add bounds check",
				Body:       "Avoid panic on out-of-range idx.",
				Suggestion: "if idx >= 0 && idx < len(items) { return items[idx] }",
			},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Runner:            &fakeRunner{report: passingReport()},
		ReviewStore:       store,
		ReviewRouter:      router,
		ReviewSignerKeyID: "flex-key-1",
		ReviewSignerKey:   priv,
		BatchPollInterval: 10 * time.Minute, // prove flex bypasses batch polling delay
	})
	defer srv.Shutdown(context.Background())

	// 1. `/ask` via issue_comment webhook.
	askEv := IssueCommentEvent{
		Action: "created",
		Issue: IssueBody{
			Number:      42,
			State:       "open",
			PullRequest: &IssuePullRequestRef{URL: "https://api.github.com/repos/acme/widget/pulls/42"},
		},
		Comment: CommentBody{
			ID:   501,
			Body: "/ask why is Lookup unsafe?",
			User: CommentUser{ID: 9, Login: "alice", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	}
	askBytes, _ := json.Marshal(askEv)
	rec := postWebhook(srv.Handler(), askBytes, ComputeWebhookSignature(testSecret, askBytes), "deliv-ask-1", "issue_comment")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for /ask, got %d (%s)", rec.Code, rec.Body.String())
	}

	// 2. `/improve` via pull_request_review_comment webhook.
	impEv := PullRequestReviewCommentEvent{
		Action: "created",
		PullRequest: PullRequestBody{
			Number: 42,
			State:  "open",
			Base:   GitCommitRef{SHA: testBaseSHA},
			Head:   GitCommitRef{SHA: testHeadSHA},
		},
		Comment: CommentBody{
			ID:   502,
			Body: "/improve suggest a safer version",
			User: CommentUser{ID: 9, Login: "alice", Type: "User"},
		},
		Repository: RepositoryBody{
			ID: 42, Name: "widget", FullName: "acme/widget", Visibility: "public",
			Owner: AccountOwner{ID: 1001, Login: "acme"},
		},
		Installation: InstallationRef{ID: 777},
	}
	impBytes, _ := json.Marshal(impEv)
	rec2 := postWebhook(srv.Handler(), impBytes, ComputeWebhookSignature(testSecret, impBytes), "deliv-imp-1", "pull_request_review_comment")
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for /improve, got %d (%s)", rec2.Code, rec2.Body.String())
	}
	var impResp map[string]any
	_ = json.Unmarshal(rec2.Body.Bytes(), &impResp)
	impJobID := impResp["job_id"].(string)

	// 3. Bot comments and non-slash comments must be ignored.
	botEv := askEv
	botEv.Comment.User = CommentUser{ID: 1, Login: "devcouncil[bot]", Type: "Bot"}
	botBytes, _ := json.Marshal(botEv)
	botRec := postWebhook(srv.Handler(), botBytes, ComputeWebhookSignature(testSecret, botBytes), "deliv-bot-1", "issue_comment")
	if botRec.Code != http.StatusOK || !strings.Contains(botRec.Body.String(), "ignored_bot_comment") {
		t.Fatalf("expected bot comment ignored, got %d (%s)", botRec.Code, botRec.Body.String())
	}

	waitIdle(t, srv)

	gh.mu.Lock()
	defer gh.mu.Unlock()
	if len(gh.issueComments) != 1 || !strings.Contains(gh.issueComments[0], "bounds check") {
		t.Fatalf("expected /ask flex comment posted, got %+v", gh.issueComments)
	}
	if len(gh.reviewsPosted) != 1 || len(gh.reviewsPosted[0].Comments) != 1 {
		t.Fatalf("expected /improve inline PR review posted, got %+v", gh.reviewsPosted)
	}

	// Verify signed PRReviewRecord for the flex job.
	signedRec, ok, err := store.GetPRReviewRecord(impJobID)
	if err != nil || !ok || signedRec.Lane != dc.PRReviewLaneFlex {
		t.Fatalf("expected signed flex PRReviewRecord, got ok=%v err=%v rec=%+v", ok, err, signedRec)
	}
	trusted := dc.NewReviewSigners(map[string]ed25519.PublicKey{"flex-key-1": pub})
	if err := signedRec.VerifySignature(trusted); err != nil {
		t.Fatalf("flex PRReviewRecord signature invalid: %v", err)
	}
}

func TestFailClosedEgressScrubbingSuppressesUnscrubbedReview(t *testing.T) {
	store, err := NewFileJobStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewFileJobStore: %v", err)
	}
	_, priv, _ := ed25519.GenerateKey(nil)
	gh := &recordingGitHub{}
	router := newFakeReviewRouter()

	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Runner:            &fakeRunner{report: passingReport()},
		Scrubber:          &redact.Scrubber{RequireBinary: true}, // forces fail-closed error
		ReviewStore:       store,
		ReviewRouter:      router,
		ReviewSignerKeyID: "svc-key-1",
		ReviewSignerKey:   priv,
		BatchPollInterval: 20 * time.Millisecond,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayloadWithActionAndHead(t, "opened", testHeadSHA)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-scrub-1", "pull_request")
	var r map[string]any
	_ = json.Unmarshal(rec.Body.Bytes(), &r)
	jobID := r["review_job_id"].(string)

	sub := waitForJobState(t, store, jobID, JobStateBatchSubmitted)
	router.CompleteBatch(sub.BatchJobID, &modelrouter.ReviewOutcome{
		Lane:    dc.PRReviewLaneBatch,
		Summary: "Unscrubbed output",
		Reviewers: []dc.ReviewerRun{
			{ID: "r1", Persona: "security_auditor", Model: modelrouter.DefaultBatchModelID, Status: dc.ReviewerCompleted},
		},
	})

	waitForJobState(t, store, jobID, JobStateFailed)

	gh.mu.Lock()
	defer gh.mu.Unlock()
	if len(gh.reviewsPosted) != 0 {
		t.Fatalf("fail-closed scrubber failure must never publish a PR review, got %+v", gh.reviewsPosted)
	}
}

func TestHTTPGitHubClientPermissionsAndReviewEndpoints(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("rsa.GenerateKey: %v", err)
	}

	var gotPermissions map[string]string
	var stickyPatched bool
	var reviewPosted bool

	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var reqBody struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&reqBody)
			gotPermissions = reqBody.Permissions
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_review_token"}`))

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/pulls/42/reviews":
			reviewPosted = true
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":301,"state":"COMMENTED"}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/issues/42/comments":
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`[{"id":401,"body":"<!-- devcouncil:pr-review-status -->\nold"}]`))

		case r.Method == http.MethodPatch && r.URL.Path == "/repos/acme/widget/issues/comments/401":
			stickyPatched = true
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":401,"body":"updated"}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/42":
			if r.Header.Get("Accept") == "application/vnd.github.v3.diff" {
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(testReviewDiff))
				return
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"number":42,"state":"open","base":{"sha":"` + testBaseSHA + `"},"head":{"sha":"` + testHeadSHA + `"}}`))

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "999",
		PrivateKey: privKey,
		APIBase:    ghSrv.URL,
	}

	tok, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if gotPermissions["pull_requests"] != "write" || gotPermissions["issues"] != "write" || gotPermissions["checks"] != "write" || gotPermissions["contents"] != "read" {
		t.Fatalf("unexpected installation token permissions: %+v", gotPermissions)
	}

	if _, err := client.CreatePullRequestReview(context.Background(), tok, "acme", "widget", 42, PullRequestReviewRequest{
		CommitID: testHeadSHA,
		Body:     "Review summary",
		Event:    "COMMENT",
	}); err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if !reviewPosted {
		t.Fatal("expected PR review endpoint to be called")
	}

	if _, err := client.UpsertStickyComment(context.Background(), tok, "acme", "widget", 42, prreview.StickyStatusMarker, prreview.StickyStatusMarker+"\nnew"); err != nil {
		t.Fatalf("UpsertStickyComment: %v", err)
	}
	if !stickyPatched {
		t.Fatal("expected existing sticky comment to be patched in place")
	}

	pr, err := client.GetPullRequest(context.Background(), tok, "acme", "widget", 42)
	if err != nil || pr.Head.SHA != testHeadSHA {
		t.Fatalf("GetPullRequest failed: pr=%+v err=%v", pr, err)
	}
	diff, err := client.GetPullRequestDiff(context.Background(), tok, "acme", "widget", 42)
	if err != nil || !strings.Contains(diff, "pkg/service.go") {
		t.Fatalf("GetPullRequestDiff failed: diff=%q err=%v", diff, err)
	}
}
