package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type fakeDetailedRunner struct {
	mu       sync.Mutex
	calls    []RunRequest
	outcomes map[string]RunOutcome
	errs     map[string]error
}

func (f *fakeDetailedRunner) Run(ctx context.Context, req RunRequest) (prgate.Report, error) {
	out, err := f.RunDetailed(ctx, req)
	return out.Report, err
}

func (f *fakeDetailedRunner) RunDetailed(_ context.Context, req RunRequest) (RunOutcome, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	if err, ok := f.errs[req.HeadSHA]; ok {
		return RunOutcome{}, err
	}
	if out, ok := f.outcomes[req.HeadSHA]; ok {
		return out, nil
	}
	return RunOutcome{Report: passingReport()}, nil
}

type fakeVerifyRunner struct {
	mu      sync.Mutex
	calls   []RunRequest
	reports map[string]ManviVerifyReport
	err     error
}

func (f *fakeVerifyRunner) Verify(_ context.Context, req RunRequest) (ManviVerifyReport, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	if f.err != nil {
		return ManviVerifyReport{}, f.err
	}
	if r, ok := f.reports[req.HeadSHA]; ok {
		return r, nil
	}
	return ManviVerifyReport{Passed: true, Summary: "Manvi verification passed."}, nil
}

func makeNumberedPRPayload(t *testing.T, action string, prNum int, baseRef, headSHA string, repoID, installID int64) []byte {
	t.Helper()
	state := "open"
	if action == "closed" {
		state = "closed"
	}
	ev := PullRequestEvent{
		Action: action,
		Number: prNum,
		PullRequest: PullRequestBody{
			Number: prNum,
			State:  state,
			Base:   GitCommitRef{Ref: baseRef, SHA: testBaseSHA},
			Head:   GitCommitRef{Ref: fmt.Sprintf("feat/pr-%d", prNum), SHA: headSHA},
		},
		Repository: RepositoryBody{
			ID:         repoID,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: installID},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal pr payload: %v", err)
	}
	return b
}

func makeMergeGroupPayload(t *testing.T, baseRef, headSHA string, repoID, installID int64) []byte {
	t.Helper()
	ev := MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			HeadSHA: headSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-10-1234",
			BaseSHA: testBaseSHA,
			BaseRef: baseRef,
		},
		Repository: RepositoryBody{
			ID:         repoID,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: installID},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal merge_group payload: %v", err)
	}
	return b
}

func TestHTTPGitHubClientRequestsPullRequestsReadAndListsPRs(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(privKey),
	})
	parsedKey, err := ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		t.Fatalf("parse PEM: %v", err)
	}

	var gotPerms map[string]string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var body struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			gotPerms = body.Permissions
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_pr_read_token"}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"number":11,"state":"open","base":{"ref":"main","sha":"` + testBaseSHA + `"},"head":{"sha":"` + testHeadSHA + `"}}]`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/11":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"number":11,"state":"open","base":{"ref":"main","sha":"` + testBaseSHA + `"},"head":{"sha":"` + testHeadSHA + `"}}`))

		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: parsedKey,
		APIBase:    ghSrv.URL,
		Now:        func() time.Time { return time.Unix(1_700_000_000, 0) },
	}
	tok, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if gotPerms["pull_requests"] != "read" || gotPerms["contents"] != "read" || gotPerms["checks"] != "write" {
		t.Fatalf("expected pull_requests:read + contents:read + checks:write, got %+v", gotPerms)
	}
	list, err := client.ListOpenPullRequests(context.Background(), tok, "acme", "widget", "", 100)
	if err != nil || len(list) != 1 || list[0].Number != 11 || list[0].Base.Ref != "main" {
		t.Fatalf("ListOpenPullRequests: err=%v list=%+v", err, list)
	}
	one, err := client.GetPullRequest(context.Background(), tok, "acme", "widget", 11)
	if err != nil || one == nil || one.HeadSHA != testHeadSHA {
		t.Fatalf("GetPullRequest: err=%v one=%+v", err, one)
	}
}

func TestSemanticDevMap1HopCollisionAndCloseClearsSibling(t *testing.T) {
	pr1SHA := strings.Repeat("a", 40)
	pr2SHA := strings.Repeat("b", 40)

	// PR #1 edits callee in pkg/callee.go whose 1-hop caller is bar in pkg/caller.go.
	blast1 := prgate.QualifyBlast(&devmap.Blast{
		Change:       testBaseSHA + ".." + pr1SHA,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/callee.go", Status: "modified"}},
		Seeds:        []devmap.BlastSeed{{FilePath: "pkg/callee.go", QualifiedName: "pkg.Callee", StartLine: 1, EndLine: 5}},
		Impacted:     []devmap.BlastImpact{{Distance: 1, FilePath: "pkg/caller.go", QualifiedName: "pkg.Caller"}},
		Tests:        []devmap.BlastTest{},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}, nil, pr1SHA)

	// PR #2 edits caller in pkg/caller.go (completely disjoint file!).
	blast2 := prgate.QualifyBlast(&devmap.Blast{
		Change:       testBaseSHA + ".." + pr2SHA,
		Complete:     true,
		ChangedFiles: []devmap.BlastChangedFile{{Path: "pkg/caller.go", Status: "modified"}},
		Seeds:        []devmap.BlastSeed{{FilePath: "pkg/caller.go", QualifiedName: "pkg.Caller", StartLine: 10, EndLine: 20}},
		Impacted:     []devmap.BlastImpact{},
		Tests:        []devmap.BlastTest{},
		Unattributed: []devmap.BlastUnattributed{},
		Unavailable:  []devmap.BlastUnavailable{},
	}, nil, pr2SHA)

	rep1 := passingReport()
	rep1.HeadSHA = pr1SHA
	rep1.Blast = blast1

	rep2 := passingReport()
	rep2.HeadSHA = pr2SHA
	rep2.Blast = blast2

	store, err := NewFileCollisionStore(filepath.Join(t.TempDir(), "collisions.json"))
	if err != nil {
		t.Fatalf("NewFileCollisionStore: %v", err)
	}
	gh := &fakeGitHub{}
	runner := &fakeDetailedRunner{
		outcomes: map[string]RunOutcome{
			pr1SHA: {Report: rep1, ChangedFiles: []string{"pkg/callee.go"}, PatchIDs: []string{strings.Repeat("1", 40)}},
			pr2SHA: {Report: rep2, ChangedFiles: []string{"pkg/caller.go"}, PatchIDs: []string{strings.Repeat("2", 40)}},
		},
	}
	verifyRunner := &fakeVerifyRunner{}

	srv := NewServer(ServerConfig{
		WebhookSecret:  testSecret,
		GitHub:         gh,
		Runner:         runner,
		VerifyRunner:   verifyRunner,
		CollisionStore: store,
	})
	defer srv.Shutdown(context.Background())

	// 1. Open PR #1 -> clean devcouncil/pr-dedup.
	p1 := makeNumberedPRPayload(t, "opened", 1, "main", pr1SHA, 42, 777)
	rec := postWebhook(srv.Handler(), p1, ComputeWebhookSignature(testSecret, p1), "deliv-sem-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("PR #1 open expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	// 2. Open PR #2 -> 1-hop DevMap semantic collision warning on BOTH PR #2 and PR #1!
	p2 := makeNumberedPRPayload(t, "opened", 2, "main", pr2SHA, 42, 777)
	rec = postWebhook(srv.Handler(), p2, ComputeWebhookSignature(testSecret, p2), "deliv-sem-2", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("PR #2 open expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	gh.mu.Lock()
	var pr1Dedup, pr2Dedup *CheckRunRequest
	for i := range gh.createCalls {
		c := &gh.createCalls[i]
		if c.Name != DedupCheckRunName {
			continue
		}
		if c.HeadSHA == pr1SHA {
			pr1Dedup = c
		}
		if c.HeadSHA == pr2SHA {
			pr2Dedup = c
		}
	}
	gh.mu.Unlock()

	if pr1Dedup == nil || pr1Dedup.Conclusion != "action_required" || !strings.Contains(pr1Dedup.Output.Summary, "#2") {
		t.Fatalf("expected PR #1 to receive updated semantic collision warning referencing #2, got %+v", pr1Dedup)
	}
	if pr2Dedup == nil || pr2Dedup.Conclusion != "action_required" || !strings.Contains(pr2Dedup.Output.Summary, "#1") {
		t.Fatalf("expected PR #2 to receive semantic collision warning referencing #1, got %+v", pr2Dedup)
	}
	// Privacy invariant: raw symbol names must never appear in check run output.
	if strings.Contains(pr1Dedup.Output.Summary, "Callee") || strings.Contains(pr1Dedup.Output.Summary, "Caller") {
		t.Fatalf("raw symbol name leaked into devcouncil/pr-dedup summary: %s", pr1Dedup.Output.Summary)
	}

	// 3. Close PR #2 -> removes PR #2 from index and clears PR #1's devcouncil/pr-dedup to success.
	p2Close := makeNumberedPRPayload(t, "closed", 2, "main", pr2SHA, 42, 777)
	rec = postWebhook(srv.Handler(), p2Close, ComputeWebhookSignature(testSecret, p2Close), "deliv-sem-3", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("PR #2 close expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	gh.mu.Lock()
	var latestPR1Dedup *CheckRunRequest
	for i := range gh.createCalls {
		c := &gh.createCalls[i]
		if c.Name == DedupCheckRunName && c.HeadSHA == pr1SHA {
			latestPR1Dedup = c
		}
	}
	gh.mu.Unlock()

	if latestPR1Dedup == nil || latestPR1Dedup.Conclusion != "success" {
		t.Fatalf("expected PR #1 devcouncil/pr-dedup to clear to success after PR #2 closed, got %+v", latestPR1Dedup)
	}
	remaining, err := store.ListOpenPRs(context.Background(), TenantKey{InstallationID: 777, RepositoryID: 42}, "main")
	if err != nil || len(remaining) != 1 || remaining[0].PRNumber != 1 {
		t.Fatalf("expected only PR #1 remaining in store, got err=%v remaining=%+v", err, remaining)
	}
}

func TestMergeGroupPostsAllThreeCheckRunsAndFailsClosed(t *testing.T) {
	mgHead := strings.Repeat("c", 40)
	store, err := NewFileCollisionStore("")
	if err != nil {
		t.Fatal(err)
	}
	// Seed a clean open PR (no collisions).
	if err := store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:       TenantKey{InstallationID: 777, RepositoryID: 42},
		BaseRef:      "main",
		PRNumber:     10,
		HeadSHA:      strings.Repeat("a", 40),
		ChangedFiles: []string{"pkg/a.go"},
	}); err != nil {
		t.Fatal(err)
	}

	gh := &fakeGitHub{}
	rep := passingReport()
	rep.HeadSHA = mgHead
	runner := &fakeDetailedRunner{outcomes: map[string]RunOutcome{mgHead: {Report: rep}}}
	verifyRunner := &fakeVerifyRunner{reports: map[string]ManviVerifyReport{mgHead: {Passed: true, Summary: "All checks verified."}}}

	srv := NewServer(ServerConfig{
		WebhookSecret:  testSecret,
		GitHub:         gh,
		Runner:         runner,
		VerifyRunner:   verifyRunner,
		CollisionStore: store,
	})
	defer srv.Shutdown(context.Background())

	body := makeMergeGroupPayload(t, "refs/heads/main", mgHead, 42, 777)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-mg-ok", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("merge_group expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	byName := map[string]CheckRunRequest{}
	gh.mu.Lock()
	for _, c := range gh.createCalls {
		if c.HeadSHA == mgHead {
			byName[c.Name] = c
		}
	}
	gh.mu.Unlock()

	for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := byName[name]
		if !ok {
			t.Fatalf("missing required merge_group check run %q (got %+v)", name, byName)
		}
		if cr.Conclusion != "success" {
			t.Fatalf("expected %q conclusion success, got %q", name, cr.Conclusion)
		}
	}

	// Now seed a colliding PR #11 (duplicate patch-id) + degraded verify runner -> fail closed!
	dupPatch := strings.Repeat("d", 40)
	_ = store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:   TenantKey{InstallationID: 777, RepositoryID: 42},
		BaseRef:  "main",
		PRNumber: 10,
		HeadSHA:  strings.Repeat("a", 40),
		PatchIDs: []string{dupPatch},
	})
	_ = store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:   TenantKey{InstallationID: 777, RepositoryID: 42},
		BaseRef:  "main",
		PRNumber: 11,
		HeadSHA:  strings.Repeat("b", 40),
		PatchIDs: []string{dupPatch},
	})
	verifyRunner.err = errors.New("manvi verify crashed")

	mgHead2 := strings.Repeat("e", 40)
	runner.outcomes[mgHead2] = RunOutcome{Report: prgate.Report{
		Schema:  prgate.SchemaVersion,
		Outcome: prgate.OutcomeError,
		Summary: prgate.SummaryCounts{Degraded: 1},
	}}
	body2 := makeMergeGroupPayload(t, "refs/heads/main", mgHead2, 42, 777)
	rec2 := postWebhook(srv.Handler(), body2, ComputeWebhookSignature(testSecret, body2), "deliv-mg-fail", "merge_group")
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("merge_group fail test expected 202, got %d", rec2.Code)
	}
	waitIdle(t, srv)

	byName2 := map[string]CheckRunRequest{}
	gh.mu.Lock()
	for _, c := range gh.createCalls {
		if c.HeadSHA == mgHead2 {
			byName2[c.Name] = c
		}
	}
	gh.mu.Unlock()
	for _, name := range []string{CheckRunName, VerifyCheckRunName, DedupCheckRunName} {
		cr, ok := byName2[name]
		if !ok {
			t.Fatalf("missing required merge_group check run %q", name)
		}
		if cr.Conclusion != "failure" {
			t.Fatalf("degraded/colliding merge_group %q MUST conclude failure (never neutral), got %q", name, cr.Conclusion)
		}
	}
}

func TestOutOfOrderWebhookReconciliationAndBoundedFanout(t *testing.T) {
	store, err := NewFileCollisionStore("")
	if err != nil {
		t.Fatal(err)
	}
	tenant := TenantKey{InstallationID: 777, RepositoryID: 42}
	sharedFile := "pkg/shared.go"

	// Seed 15 sibling PRs touching pkg/shared.go so fanout cap (10) is exercised.
	for i := 1; i <= 15; i++ {
		sha := fmt.Sprintf("%040x", i)
		if err := store.UpsertPR(context.Background(), PRIndexRecord{
			Tenant:       tenant,
			BaseRef:      "main",
			PRNumber:     i,
			HeadSHA:      sha,
			ChangedFiles: []string{sharedFile},
		}); err != nil {
			t.Fatal(err)
		}
	}

	newSHA := strings.Repeat("f", 40)
	staleSHA := strings.Repeat("9", 40)
	gh := &fakeGitHub{
		prByNumber: map[int]PullRequestSummary{
			99: {Number: 99, State: "open", BaseRef: "main", HeadSHA: newSHA},
		},
	}
	runner := &fakeDetailedRunner{
		outcomes: map[string]RunOutcome{
			staleSHA: {Report: passingReport(), ChangedFiles: []string{sharedFile}},
			newSHA:   {Report: passingReport(), ChangedFiles: []string{sharedFile}},
		},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret:  testSecret,
		GitHub:         gh,
		Runner:         runner,
		CollisionStore: store,
	})
	defer srv.Shutdown(context.Background())

	// 1. Stale delivery for PR #99 (HeadSHA != authoritative newSHA) must NOT mutate the index.
	staleBody := makeNumberedPRPayload(t, "synchronize", 99, "main", staleSHA, 42, 777)
	staleRec := postWebhook(srv.Handler(), staleBody, ComputeWebhookSignature(testSecret, staleBody), "deliv-stale-99", "pull_request")
	if staleRec.Code != http.StatusAccepted {
		t.Fatalf("stale delivery expected 202, got %d (%s)", staleRec.Code, staleRec.Body.String())
	}
	waitIdle(t, srv)

	if _, found, _ := store.GetPR(context.Background(), tenant, "main", 99); found {
		t.Fatalf("stale out-of-order delivery must not insert PR #99 into index")
	}

	// 2. Authoritative delivery for PR #99 -> inserts PR #99 and caps sibling fanout at 10 (1 target + 10 siblings = 11 dedup check runs).
	freshBody := makeNumberedPRPayload(t, "synchronize", 99, "main", newSHA, 42, 777)
	freshRec := postWebhook(srv.Handler(), freshBody, ComputeWebhookSignature(testSecret, freshBody), "deliv-fresh-99", "pull_request")
	if freshRec.Code != http.StatusAccepted {
		t.Fatalf("fresh delivery expected 202, got %d (%s)", freshRec.Code, freshRec.Body.String())
	}
	waitIdle(t, srv)

	dedupCount := 0
	gh.mu.Lock()
	for _, c := range gh.createCalls {
		if c.Name == DedupCheckRunName {
			dedupCount++
		}
	}
	gh.mu.Unlock()
	if dedupCount != 1+DefaultMaxSiblingFanout {
		t.Fatalf("expected 1 target + %d capped sibling dedup check runs (%d total), got %d",
			DefaultMaxSiblingFanout, 1+DefaultMaxSiblingFanout, dedupCount)
	}
}

func TestSQLiteWALCollisionStoreTenantIsolation(t *testing.T) {
	if _, err := exec.LookPath("sqlite3"); err != nil {
		t.Skip("sqlite3 binary not available")
	}
	dbPath := filepath.Join(t.TempDir(), "collisions.sqlite")
	store, err := NewSQLiteCollisionStore(context.Background(), dbPath, "")
	if err != nil {
		t.Fatalf("NewSQLiteCollisionStore: %v", err)
	}
	defer store.Close()

	tenantA := TenantKey{InstallationID: 100, RepositoryID: 1000}
	tenantB := TenantKey{InstallationID: 200, RepositoryID: 2000}

	recA := PRIndexRecord{
		Tenant:            tenantA,
		BaseRef:           "main",
		PRNumber:          7,
		BaseSHA:           testBaseSHA,
		HeadSHA:           strings.Repeat("a", 40),
		PatchIDs:          []string{strings.Repeat("1", 40)},
		ChangedFiles:      []string{"pkg/a.go", ".env.production"},
		SeedSymbolIDs:     []string{prgate.OpaqueSymbolID("pkg/a.go", "pkg.Foo")},
		ImpactedSymbolIDs: []string{prgate.OpaqueSymbolID("pkg/b.go", "pkg.Bar")},
	}
	recB := PRIndexRecord{
		Tenant:       tenantB,
		BaseRef:      "main",
		PRNumber:     7,
		BaseSHA:      testBaseSHA,
		HeadSHA:      strings.Repeat("b", 40),
		ChangedFiles: []string{"pkg/a.go"},
	}

	if err := store.UpsertPR(context.Background(), recA); err != nil {
		t.Fatalf("UpsertPR A: %v", err)
	}
	if err := store.UpsertPR(context.Background(), recB); err != nil {
		t.Fatalf("UpsertPR B: %v", err)
	}

	listA, err := store.ListOpenPRs(context.Background(), tenantA, "main")
	if err != nil || len(listA) != 1 || listA[0].HeadSHA != recA.HeadSHA {
		t.Fatalf("tenantA isolation failed: err=%v list=%+v", err, listA)
	}
	// Secret path spelling (.env.production) must never be persisted.
	for _, f := range listA[0].ChangedFiles {
		if strings.Contains(f, ".env") {
			t.Fatalf("secret path leaked into collision store: %v", listA[0].ChangedFiles)
		}
	}

	listB, err := store.ListOpenPRs(context.Background(), tenantB, "main")
	if err != nil || len(listB) != 1 || listB[0].HeadSHA != recB.HeadSHA {
		t.Fatalf("tenantB isolation failed: err=%v list=%+v", err, listB)
	}

	deleted, err := store.DeletePR(context.Background(), tenantA, "main", 7)
	if err != nil || deleted == nil || deleted.PRNumber != 7 {
		t.Fatalf("DeletePR A failed: err=%v deleted=%+v", err, deleted)
	}
	// Tenant B must be completely unaffected by Tenant A deletion.
	listB, err = store.ListOpenPRs(context.Background(), tenantB, "main")
	if err != nil || len(listB) != 1 {
		t.Fatalf("tenantB unexpectedly modified after tenantA delete: err=%v list=%+v", err, listB)
	}
}

func TestSQLiteCollisionStoreSecurityHardening(t *testing.T) {
	if _, err := exec.LookPath("sqlite3"); err != nil {
		t.Skip("sqlite3 binary not available")
	}
	dbPath := filepath.Join(t.TempDir(), "hardened.sqlite")

	// Reject arbitrary sqlite binary override.
	if _, err := NewSQLiteCollisionStore(context.Background(), dbPath, "/bin/sh"); err == nil {
		t.Fatalf("expected non-sqlite3 binary override to be rejected")
	}

	store, err := NewSQLiteCollisionStore(context.Background(), dbPath, "")
	if err != nil {
		t.Fatalf("NewSQLiteCollisionStore: %v", err)
	}
	defer store.Close()

	tenant := TenantKey{InstallationID: 10, RepositoryID: 20}

	// Reject base_ref with newline / sqlite3 dot-command injection attempt.
	if err := store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:   tenant,
		BaseRef:  "main\n.shell echo pwned",
		PRNumber: 1,
		HeadSHA:  strings.Repeat("a", 40),
	}); err == nil {
		t.Fatalf("expected base_ref with control characters to be rejected")
	}

	// Safely round-trip SQL metacharacters via hex-encoded SQL literals.
	trickyRef := "release/v1'; DROP TABLE pr_collision_index; --"
	if err := store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:       tenant,
		BaseRef:      trickyRef,
		PRNumber:     2,
		BaseSHA:      testBaseSHA,
		HeadSHA:      strings.Repeat("b", 40),
		ChangedFiles: []string{"pkg/safe.go"},
	}); err != nil {
		t.Fatalf("UpsertPR with SQL metacharacters failed: %v", err)
	}
	got, found, err := store.GetPR(context.Background(), tenant, trickyRef, 2)
	if err != nil || !found || got == nil || got.BaseRef != trickyRef {
		t.Fatalf("GetPR round-trip failed: err=%v found=%v got=%+v", err, found, got)
	}
}

func TestRunManviVerifySecurityAndFailClosed(t *testing.T) {
	workDir := t.TempDir()
	repoDir := filepath.Join(workDir, "repo")
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatal(err)
	}
	baseEnv := allowlistedSubprocessEnv(workDir, workDir)

	// 1. Binary inside untrusted repo checkout MUST be rejected.
	inRepoBin := filepath.Join(repoDir, "manvi")
	// #nosec G306 -- test executable stand-in.
	if err := os.WriteFile(inRepoBin, []byte("#!/bin/sh\necho '{\"passed\":true}'\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	rep := runManviVerify(context.Background(), inRepoBin, repoDir, workDir, baseEnv, testBaseSHA, testHeadSHA, 10*time.Second)
	if rep.Passed || !rep.Degraded || rep.ErrorCode != "manvi_verify_invalid_binary" {
		t.Fatalf("expected in-repo binary to be rejected, got %+v", rep)
	}

	// 2. Invalid commit SHA MUST be rejected.
	outBin := filepath.Join(workDir, "manvi-ok.sh")
	// #nosec G306 -- test executable stand-in.
	if err := os.WriteFile(outBin, []byte("#!/bin/sh\necho '{\"passed\":true,\"summary\":\"verified ok\"}'\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	rep = runManviVerify(context.Background(), outBin, repoDir, workDir, baseEnv, "--malicious", testHeadSHA, 10*time.Second)
	if rep.Passed || !rep.Degraded || rep.ErrorCode != "manvi_verify_invalid_sha" {
		t.Fatalf("expected invalid SHA to be rejected, got %+v", rep)
	}

	// 3. Exit 0 with empty/malformed JSON MUST fail closed (never report Passed: true).
	emptyBin := filepath.Join(workDir, "manvi-empty.sh")
	// #nosec G306 -- test executable stand-in.
	if err := os.WriteFile(emptyBin, []byte("#!/bin/sh\nexit 0\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	rep = runManviVerify(context.Background(), emptyBin, repoDir, workDir, baseEnv, testBaseSHA, testHeadSHA, 10*time.Second)
	if rep.Passed || !rep.Degraded || rep.ErrorCode != "manvi_verify_invalid_output" {
		t.Fatalf("expected empty JSON output to fail closed, got %+v", rep)
	}

	// 4. Valid pinned binary outside repoDir with valid JSON verdict succeeds.
	rep = runManviVerify(context.Background(), outBin, repoDir, workDir, baseEnv, testBaseSHA, testHeadSHA, 10*time.Second)
	if !rep.Passed || rep.Degraded || rep.Summary != "verified ok" {
		t.Fatalf("expected valid manvi verify verdict to pass, got %+v", rep)
	}
}

func TestFailedRunnerPreservesCollisionEvidenceAndFailsClosed(t *testing.T) {
	store, err := NewFileCollisionStore("")
	if err != nil {
		t.Fatal(err)
	}
	tenant := TenantKey{InstallationID: 777, RepositoryID: 42}
	origSHA := strings.Repeat("a", 40)
	if err := store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:       tenant,
		BaseRef:      "main",
		PRNumber:     1,
		HeadSHA:      origSHA,
		ChangedFiles: []string{"pkg/important.go"},
	}); err != nil {
		t.Fatal(err)
	}

	failSHA := strings.Repeat("b", 40)
	gh := &fakeGitHub{}
	runner := &fakeDetailedRunner{
		errs: map[string]error{failSHA: errors.New("runner crashed")},
	}
	srv := NewServer(ServerConfig{
		WebhookSecret:  testSecret,
		GitHub:         gh,
		Runner:         runner,
		CollisionStore: store,
	})
	defer srv.Shutdown(context.Background())

	body := makeNumberedPRPayload(t, "synchronize", 1, "main", failSHA, 42, 777)
	rec := postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "deliv-fail-1", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec.Code)
	}
	waitIdle(t, srv)

	// Existing collision record MUST still be intact.
	got, found, err := store.GetPR(context.Background(), tenant, "main", 1)
	if err != nil || !found || got == nil || len(got.ChangedFiles) != 1 || got.ChangedFiles[0] != "pkg/important.go" {
		t.Fatalf("failed runner erased prior collision evidence: err=%v found=%v got=%+v", err, found, got)
	}
	// Dedup check run MUST fail closed.
	var dedup *CheckRunRequest
	gh.mu.Lock()
	for i := range gh.createCalls {
		if gh.createCalls[i].Name == DedupCheckRunName {
			c := gh.createCalls[i]
			dedup = &c
		}
	}
	gh.mu.Unlock()
	if dedup == nil || dedup.Conclusion != "failure" {
		t.Fatalf("expected degraded failure dedup check run on runner error, got %+v", dedup)
	}
}

func TestFileCollisionStoreRollbackOnPersistError(t *testing.T) {
	// Point path at an existing directory so os.Rename fails deterministically.
	badPath := t.TempDir()
	store := &FileCollisionStore{
		path:    badPath,
		records: make(map[indexCompositeKey]PRIndexRecord),
	}
	tenant := TenantKey{InstallationID: 1, RepositoryID: 2}
	err := store.UpsertPR(context.Background(), PRIndexRecord{
		Tenant:   tenant,
		BaseRef:  "main",
		PRNumber: 5,
		HeadSHA:  strings.Repeat("a", 40),
	})
	if err == nil {
		t.Fatalf("expected persist error when path is a directory")
	}
	if _, found, _ := store.GetPR(context.Background(), tenant, "main", 5); found {
		t.Fatalf("in-memory state was not rolled back after failed UpsertPR persist")
	}
}
