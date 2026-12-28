package prgate

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestBotLoginMatches(t *testing.T) {
	cases := []struct {
		name     string
		typ      string
		login    string
		expected string
		want     bool
	}{
		{"graphql bot without suffix", "Bot", "devcouncil-app", "devcouncil-app[bot]", true},
		{"graphql bot with suffix", "Bot", "devcouncil-app[bot]", "devcouncil-app[bot]", true},
		{"graphql user same slug", "User", "devcouncil-app", "devcouncil-app[bot]", false},
		{"graphql other bot", "Bot", "coderabbitai", "devcouncil-app[bot]", false},
		{"empty type exact bot login", "", "github-actions[bot]", "github-actions[bot]", true},
		{"empty type human login", "", "alice", "github-actions[bot]", false},
		{"empty login", "Bot", "", "github-actions[bot]", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := BotLoginMatches(tc.typ, tc.login, tc.expected); got != tc.want {
				t.Fatalf("BotLoginMatches(%q, %q, %q) = %v, want %v", tc.typ, tc.login, tc.expected, got, tc.want)
			}
		})
	}
}

func TestPlanResolvedThreadsScopeAndOwnershipSafety(t *testing.T) {
	fpFixed := FindingFingerprint("file02.go", "bug", "return x / 0")
	fpActive := FindingFingerprint("file01.go", "bug", "nil deref")
	fpUntouched := FindingFingerprint("file05.go", "security", "exec.Command(userInput)")

	threads := []ReviewThread{
		{
			ID:          "PRRT_fixed_in_scope",
			Path:        "file02.go",
			BotAuthored: true,
			RootBody:    "🟠 **Major**\n\nDivide by zero.\n\n" + FindingMarker(fpFixed),
		},
		{
			ID:          "PRRT_active_in_scope",
			Path:        "file01.go",
			BotAuthored: true,
			RootBody:    "🔴 **Blocker**\n\nNil deref.\n\n" + FindingMarker(fpActive),
		},
		{
			ID:          "PRRT_untouched_file",
			Path:        "file05.go",
			BotAuthored: true,
			RootBody:    "🔴 **Blocker**\n\nCommand injection.\n\n" + FindingMarker(fpUntouched),
		},
		{
			ID:          "PRRT_human_with_marker",
			Path:        "file02.go",
			BotAuthored: false,
			RootBody:    "Human note quoting marker\n\n" + FindingMarker(fpFixed),
		},
		{
			ID:          "PRRT_bot_without_marker",
			Path:        "file02.go",
			BotAuthored: true,
			RootBody:    "Bot note with no trailing marker",
		},
		{
			ID:          "PRRT_already_resolved",
			IsResolved:  true,
			Path:        "file02.go",
			BotAuthored: true,
			RootBody:    "Old finding\n\n" + FindingMarker(fpFixed),
		},
	}

	active := map[string]bool{fpActive: true}

	// Incremental scope: only file01.go and file02.go were reviewed.
	gotInc := PlanResolvedThreads(threads, active, ThreadReconciliationScope{
		FullPR:        false,
		ReviewedFiles: []string{"file01.go", "file02.go"},
	})
	wantInc := []string{"PRRT_fixed_in_scope"}
	if !slices.Equal(gotInc, wantInc) {
		t.Fatalf("incremental PlanResolvedThreads = %v, want %v", gotInc, wantInc)
	}

	// Incremental scope with empty ReviewedFiles must fail safe and resolve nothing.
	if gotEmpty := PlanResolvedThreads(threads, active, ThreadReconciliationScope{FullPR: false}); len(gotEmpty) != 0 {
		t.Fatalf("expected empty incremental scope to resolve nothing, got %v", gotEmpty)
	}

	// Full PR scope: resolves both file02.go and file05.go bot threads, never human/active/unmarked/resolved.
	gotFull := PlanResolvedThreads(threads, active, ThreadReconciliationScope{FullPR: true})
	wantFull := []string{"PRRT_fixed_in_scope", "PRRT_untouched_file"}
	if !slices.Equal(gotFull, wantFull) {
		t.Fatalf("full-PR PlanResolvedThreads = %v, want %v", gotFull, wantFull)
	}
}

func TestGitHubClientGraphQLReviewThreadsAndResolve(t *testing.T) {
	fp1 := FindingFingerprint("a.go", "bug", "x == nil")
	fp2 := FindingFingerprint("b.go", "bug", "y == nil")

	var (
		mu             sync.Mutex
		queryCalls     int
		mutationCalls  int
		resolvedIDs    []string
		failNextMut502 bool
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/graphql" {
			t.Errorf("unexpected path %q", r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		var req struct {
			Query     string         `json:"query"`
			Variables map[string]any `json:"variables"`
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Fatalf("decode graphql request: %v", err)
		}

		mu.Lock()
		defer mu.Unlock()

		if strings.Contains(req.Query, "resolveReviewThread") {
			mutationCalls++
			if failNextMut502 {
				failNextMut502 = false
				w.WriteHeader(http.StatusBadGateway)
				_, _ = w.Write([]byte(`{"message":"bad gateway"}`))
				return
			}
			tid, _ := req.Variables["threadId"].(string)
			if tid == "PRRT_already" {
				_ = json.NewEncoder(w).Encode(map[string]any{
					"errors": []map[string]string{{"message": "Thread is already resolved"}},
				})
				return
			}
			resolvedIDs = append(resolvedIDs, tid)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"data": map[string]any{
					"resolveReviewThread": map[string]any{
						"thread": map[string]any{"id": tid, "isResolved": true},
					},
				},
			})
			return
		}

		queryCalls++
		if req.Variables["after"] == nil {
			_ = json.NewEncoder(w).Encode(map[string]any{
				"data": map[string]any{
					"repository": map[string]any{
						"pullRequest": map[string]any{
							"reviewThreads": map[string]any{
								"pageInfo": map[string]any{"hasNextPage": true, "endCursor": "cursor-1"},
								"nodes": []map[string]any{
									{
										"id": "PRRT_1", "isResolved": false, "path": "a.go",
										"comments": map[string]any{
											"nodes": []map[string]any{{
												"body":   "Bug\n\n" + FindingMarker(fp1),
												"author": map[string]any{"__typename": "Bot", "login": "github-actions"},
											}},
										},
									},
								},
							},
						},
					},
				},
			})
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"data": map[string]any{
				"repository": map[string]any{
					"pullRequest": map[string]any{
						"reviewThreads": map[string]any{
							"pageInfo": map[string]any{"hasNextPage": false, "endCursor": ""},
							"nodes": []map[string]any{
								{
									"id": "PRRT_2", "isResolved": false, "path": "b.go",
									"comments": map[string]any{
										"nodes": []map[string]any{{
											"body":   "Human\n\n" + FindingMarker(fp2),
											"author": map[string]any{"__typename": "User", "login": "alice"},
										}},
									},
								},
							},
						},
					},
				},
			},
		})
	}))
	defer srv.Close()

	client := &GitHubClient{
		APIBase:    srv.URL,
		Token:      "test-token",
		HTTPClient: srv.Client(),
		Sleep:      func(context.Context, time.Duration) error { return nil },
	}

	threads, err := client.ListPullRequestReviewThreads(context.Background(), "acme", "repo", 42)
	if err != nil {
		t.Fatalf("ListPullRequestReviewThreads: %v", err)
	}
	if len(threads) != 2 {
		t.Fatalf("expected 2 threads across 2 pages, got %d", len(threads))
	}
	if !threads[0].BotAuthored || threads[0].ID != "PRRT_1" {
		t.Fatalf("expected PRRT_1 to be bot-authored, got %+v", threads[0])
	}
	if threads[1].BotAuthored || threads[1].ID != "PRRT_2" {
		t.Fatalf("expected PRRT_2 to be human-authored, got %+v", threads[1])
	}

	// Normal resolve succeeds.
	if err := client.ResolveReviewThread(context.Background(), "PRRT_1"); err != nil {
		t.Fatalf("ResolveReviewThread(PRRT_1): %v", err)
	}
	// Already resolved is a benign no-op.
	if err := client.ResolveReviewThread(context.Background(), "PRRT_already"); err != nil {
		t.Fatalf("expected already-resolved to be no-op, got %v", err)
	}

	// Verify mutation is non-repeatable: a 502 must NOT trigger retries.
	mu.Lock()
	failNextMut502 = true
	beforeMut := mutationCalls
	mu.Unlock()
	if err := client.ResolveReviewThread(context.Background(), "PRRT_fail502"); err == nil {
		t.Fatalf("expected 502 error from ResolveReviewThread")
	}
	mu.Lock()
	attempts := mutationCalls - beforeMut
	mu.Unlock()
	if attempts != 1 {
		t.Fatalf("expected non-repeatable mutation to make 1 attempt on 502, got %d", attempts)
	}
	if !slices.Equal(resolvedIDs, []string{"PRRT_1"}) {
		t.Fatalf("unexpected resolvedIDs: %v", resolvedIDs)
	}
}

type threadAwarePostClient struct {
	headSHA       string
	headRepoID    int64
	baseRepoID    int64
	threads       []ReviewThread
	resolvedIDs   []string
	reviewsPosted []PullRequestReviewRequest
	statuses      []string
}

func (c *threadAwarePostClient) GetPullRequest(context.Context, string, string, int) (*PullRequestInfo, error) {
	return &PullRequestInfo{
		Number:     42,
		State:      "open",
		HeadSHA:    c.headSHA,
		HeadRepoID: c.headRepoID,
		BaseRepoID: c.baseRepoID,
	}, nil
}

func (c *threadAwarePostClient) CreateCommitStatus(_ context.Context, _, _, _, state, _ string) error {
	c.statuses = append(c.statuses, state)
	return nil
}

func (c *threadAwarePostClient) UpsertStickyComment(context.Context, string, string, int, string) (int64, bool, error) {
	return 1, false, nil
}

func (c *threadAwarePostClient) CreatePullRequestReview(_ context.Context, _, _ string, _ int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	c.reviewsPosted = append(c.reviewsPosted, req)
	return &PullRequestReviewResponse{ID: 100}, nil
}

func (c *threadAwarePostClient) ListPullRequestReviewThreads(context.Context, string, string, int) ([]ReviewThread, error) {
	return c.threads, nil
}

func (c *threadAwarePostClient) ResolveReviewThread(_ context.Context, threadID string) error {
	c.resolvedIDs = append(c.resolvedIDs, threadID)
	return nil
}

func TestValidateAndPostArtifactsResolvesAddressedThreads(t *testing.T) {
	headSHA := strings.Repeat("b", 40)
	baseSHA := strings.Repeat("a", 40)
	lastSHA := strings.Repeat("c", 40)

	fpFixed := FindingFingerprint("file02.go", "bug", "old bad line")
	fpActive := FindingFingerprint("file01.go", "bug", "still bad line")
	fpUntouched := FindingFingerprint("file03.go", "bug", "untouched bad line")

	writeArtifacts := func(t *testing.T, reviewJSON string) string {
		t.Helper()
		dir := t.TempDir()
		metaBytes, err := MarshalMeta(PRMeta{
			PRNumber:   42,
			HeadSHA:    headSHA,
			BaseSHA:    baseSHA,
			HeadRepoID: 1001,
			BaseRepoID: 1001,
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-gate-meta.json"), metaBytes, 0o600); err != nil {
			t.Fatal(err)
		}
		reportBytes, _ := json.Marshal(Report{
			Schema:            SchemaVersion,
			HeadSHA:           headSHA,
			Outcome:           "pass",
			ShouldPost:        true,
			StatusState:       "success",
			StatusDescription: "all good",
		})
		if err := os.WriteFile(filepath.Join(dir, "pr-gate.json"), reportBytes, 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte(StickyMarker+"\n# Report\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), []byte(reviewJSON), 0o600); err != nil {
			t.Fatal(err)
		}
		return dir
	}

	t.Run("incremental_push_resolves_only_in_scope_addressed_threads", func(t *testing.T) {
		reviewJSON := fmt.Sprintf(`{
			"reviewed_head_sha": %q,
			"incremental_from_sha": %q,
			"files_reviewed": ["file01.go", "file02.go"],
			"summary": "Incremental review",
			"comments": [{
				"path": "file01.go", "line": 10, "side": "RIGHT",
				"severity": "major", "category": "bug", "quote": "still bad line",
				"body": "Still broken"
			}]
		}`, headSHA, lastSHA)

		client := &threadAwarePostClient{
			headSHA:    headSHA,
			headRepoID: 1001,
			baseRepoID: 1001,
			threads: []ReviewThread{
				{ID: "PRRT_fixed", Path: "file02.go", BotAuthored: true, RootBody: "Fixed\n\n" + FindingMarker(fpFixed)},
				{ID: "PRRT_active", Path: "file01.go", BotAuthored: true, RootBody: "Active\n\n" + FindingMarker(fpActive)},
				{ID: "PRRT_untouched", Path: "file03.go", BotAuthored: true, RootBody: "Untouched\n\n" + FindingMarker(fpUntouched)},
				{ID: "PRRT_human", Path: "file02.go", BotAuthored: false, RootBody: "Human\n\n" + FindingMarker(fpFixed)},
			},
		}

		err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir:          writeArtifacts(t, reviewJSON),
			Owner:                 "acme",
			Repo:                  "widget",
			BaseRepoID:            1001,
			WorkflowRunHeadSHA:    headSHA,
			WorkflowRunHeadRepoID: 1001,
			AnalysisResult:        "success",
		})
		if err != nil {
			t.Fatalf("ValidateAndPostArtifacts: %v", err)
		}
		if !slices.Equal(client.resolvedIDs, []string{"PRRT_fixed"}) {
			t.Fatalf("expected only PRRT_fixed resolved, got %v", client.resolvedIDs)
		}
		if len(client.reviewsPosted) != 1 {
			t.Fatalf("expected 1 review posted, got %d", len(client.reviewsPosted))
		}
	})

	t.Run("clean_push_zero_findings_resolves_addressed_threads_without_empty_review", func(t *testing.T) {
		reviewJSON := fmt.Sprintf(`{
			"reviewed_head_sha": %q,
			"summary": "",
			"comments": []
		}`, headSHA)

		client := &threadAwarePostClient{
			headSHA:    headSHA,
			headRepoID: 1001,
			baseRepoID: 1001,
			threads: []ReviewThread{
				{ID: "PRRT_fixed", Path: "file02.go", BotAuthored: true, RootBody: "Fixed\n\n" + FindingMarker(fpFixed)},
				{ID: "PRRT_human", Path: "file02.go", BotAuthored: false, RootBody: "Human\n\n" + FindingMarker(fpFixed)},
			},
		}

		err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir:          writeArtifacts(t, reviewJSON),
			Owner:                 "acme",
			Repo:                  "widget",
			BaseRepoID:            1001,
			WorkflowRunHeadSHA:    headSHA,
			WorkflowRunHeadRepoID: 1001,
			AnalysisResult:        "success",
		})
		if err != nil {
			t.Fatalf("ValidateAndPostArtifacts: %v", err)
		}
		if len(client.reviewsPosted) != 0 {
			t.Fatalf("expected zero empty reviews posted on clean push, got %d", len(client.reviewsPosted))
		}
		if !slices.Equal(client.resolvedIDs, []string{"PRRT_fixed"}) {
			t.Fatalf("expected PRRT_fixed resolved on clean push, got %v", client.resolvedIDs)
		}
	})
}

func TestThreadResolutionPrecisionRecallBenchmark5Runs(t *testing.T) {
	// Fixture: 10 PR files; 2 files reviewed incrementally (file01.go, file02.go);
	// 4 addressed bot threads in reviewed files (expected to resolve),
	// 2 active bot threads in reviewed files (must stay open),
	// 8 open bot threads in untouched files file03..file10 (must stay open),
	// 2 human-authored threads in reviewed files (must stay open).
	expectedResolve := map[string]bool{}
	var threads []ReviewThread
	var activeComments []PullRequestReviewComment

	for i := 1; i <= 4; i++ {
		path := fmt.Sprintf("file%02d.go", (i%2)+1)
		fp := FindingFingerprint(path, "bug", fmt.Sprintf("fixed_quote_%d", i))
		id := fmt.Sprintf("PRRT_addressed_%d", i)
		expectedResolve[id] = true
		threads = append(threads, ReviewThread{
			ID: id, Path: path, BotAuthored: true,
			RootBody: "Addressed finding\n\n" + FindingMarker(fp),
		})
	}
	for i := 1; i <= 2; i++ {
		path := fmt.Sprintf("file%02d.go", i)
		fp := FindingFingerprint(path, "bug", fmt.Sprintf("active_quote_%d", i))
		threads = append(threads, ReviewThread{
			ID: fmt.Sprintf("PRRT_active_%d", i), Path: path, BotAuthored: true,
			RootBody: "Active finding\n\n" + FindingMarker(fp),
		})
		activeComments = append(activeComments, PullRequestReviewComment{
			Path: path, Line: 10, Body: "Active finding", Fingerprint: fp,
		})
	}
	for i := 3; i <= 10; i++ {
		path := fmt.Sprintf("file%02d.go", i)
		fp := FindingFingerprint(path, "bug", fmt.Sprintf("untouched_quote_%d", i))
		threads = append(threads, ReviewThread{
			ID: fmt.Sprintf("PRRT_untouched_%d", i), Path: path, BotAuthored: true,
			RootBody: "Untouched finding\n\n" + FindingMarker(fp),
		})
	}
	for i := 1; i <= 2; i++ {
		path := fmt.Sprintf("file%02d.go", i)
		fp := FindingFingerprint(path, "bug", fmt.Sprintf("human_quote_%d", i))
		threads = append(threads, ReviewThread{
			ID: fmt.Sprintf("PRRT_human_%d", i), Path: path, BotAuthored: false,
			RootBody: "Human comment\n\n" + FindingMarker(fp),
		})
	}

	const runs = 5
	precisions := make([]float64, 0, runs)
	recalls := make([]float64, 0, runs)

	for run := 0; run < runs; run++ {
		var mu sync.Mutex
		var resolved []string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var req struct {
				Query     string         `json:"query"`
				Variables map[string]any `json:"variables"`
			}
			_ = json.NewDecoder(r.Body).Decode(&req)
			if strings.Contains(req.Query, "resolveReviewThread") {
				tid, _ := req.Variables["threadId"].(string)
				mu.Lock()
				resolved = append(resolved, tid)
				mu.Unlock()
				_ = json.NewEncoder(w).Encode(map[string]any{
					"data": map[string]any{
						"resolveReviewThread": map[string]any{
							"thread": map[string]any{"id": tid, "isResolved": true},
						},
					},
				})
				return
			}
			nodes := make([]map[string]any, 0, len(threads))
			for _, th := range threads {
				authorType, authorLogin := "User", "alice"
				if th.BotAuthored {
					authorType, authorLogin = "Bot", "github-actions"
				}
				nodes = append(nodes, map[string]any{
					"id": th.ID, "isResolved": th.IsResolved, "path": th.Path,
					"comments": map[string]any{
						"nodes": []map[string]any{{
							"body":   th.RootBody,
							"author": map[string]any{"__typename": authorType, "login": authorLogin},
						}},
					},
				})
			}
			_ = json.NewEncoder(w).Encode(map[string]any{
				"data": map[string]any{
					"repository": map[string]any{
						"pullRequest": map[string]any{
							"reviewThreads": map[string]any{
								"pageInfo": map[string]any{"hasNextPage": false, "endCursor": ""},
								"nodes":    nodes,
							},
						},
					},
				},
			})
		}))

		client := &GitHubClient{APIBase: srv.URL, Token: "tok", HTTPClient: srv.Client()}
		scope := ThreadReconciliationScope{FullPR: false, ReviewedFiles: []string{"file01.go", "file02.go"}}
		n, err := ResolveAddressedThreads(context.Background(), client, client, "acme", "repo", 42, activeComments, scope)
		srv.Close()
		if err != nil {
			t.Fatalf("run %d ResolveAddressedThreads: %v", run, err)
		}
		if n != len(resolved) {
			t.Fatalf("run %d count mismatch: n=%d len=%d", run, n, len(resolved))
		}

		tp, fpCount := 0, 0
		for _, id := range resolved {
			if expectedResolve[id] {
				tp++
			} else {
				fpCount++
			}
		}
		fnCount := len(expectedResolve) - tp
		precision := float64(tp) / float64(tp+fpCount)
		recall := float64(tp) / float64(tp+fnCount)
		precisions = append(precisions, precision)
		recalls = append(recalls, recall)
	}

	slices.Sort(precisions)
	slices.Sort(recalls)
	t.Logf("BENCHMARK_THREAD_RESOLUTION runs=%d precision_median=%.4f precision_range=[%.4f,%.4f] recall_median=%.4f recall_range=[%.4f,%.4f]",
		runs,
		precisions[runs/2], precisions[0], precisions[runs-1],
		recalls[runs/2], recalls[0], recalls[runs-1],
	)
	if precisions[0] != 1.0 || precisions[runs-1] != 1.0 || recalls[0] != 1.0 || recalls[runs-1] != 1.0 {
		t.Fatalf("expected 1.0 precision and recall with zero variance, got precisions=%v recalls=%v", precisions, recalls)
	}
}

func TestPostKeepsThreadsOpenWhenAFindingCannotBeMatched(t *testing.T) {
	headSHA := strings.Repeat("b", 40)
	thread := func(id, path string) ReviewThread {
		return ReviewThread{ID: id, Path: path, BotAuthored: true, RootBody: "Old\n\n" + FindingMarker(FindingFingerprint(path, "bug", "old quote"))}
	}
	threads := []ReviewThread{thread("one", "file01.go"), thread("two", "file02.go")}
	record := func(status, location string) string {
		return `"review_record":{"reviewers":[{"id":"r1","status":"` + status + `"}],"findings":[{"id":"f1","severity":"major","resolution":"open","summary":"Bad","location":"` + location + `"}]}`
	}
	for name, tc := range map[string]struct {
		extra string
		want  []string
	}{
		"clean":                        {`"comments":[]`, []string{"one", "two"}},
		"comment without a quote":      {`"comments":[{"path":"file01.go","line":3,"body":"Still bad"}]`, []string{"two"}},
		"unplaced in the same file":    {`"unanchored_findings":["f1"],` + record("completed", "file01.go:3"), []string{"two"}},
		"unplaced with no file":        {`"unanchored_findings":["f1"],` + record("completed", ""), nil},
		"unplaced and not in a record": {`"unanchored_findings":["f1"]`, nil},
		"unreadable unplaced list":     {`"unanchored_findings":{"f1":true}`, nil},
		"unreadable record":            {`"review_record":[1]`, nil},
		"a reviewer failed":            {record("failed", "file01.go:3"), nil},
	} {
		t.Run(name, func(t *testing.T) {
			req, _, scope, err := parseManviReviewArtifactWithScope([]byte(`{"reviewed_head_sha":"`+headSHA+`",`+tc.extra+`}`), headSHA)
			if err != nil {
				t.Fatal(err)
			}
			client := &threadAwarePostClient{threads: threads}
			if _, err := ResolveAddressedThreads(context.Background(), client, client, "acme", "widget", 42, slices.Concat(req.Comments, req.Unplaced), scope); err != nil {
				t.Fatal(err)
			}
			if !slices.Equal(client.resolvedIDs, tc.want) {
				t.Errorf("resolved %v, want %v", client.resolvedIDs, tc.want)
			}
		})
	}
}
