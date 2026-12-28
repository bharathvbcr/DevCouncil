package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

type fakePostClient struct {
	livePR           *PullRequestInfo
	livePRErr        error
	statusCalls      []statusCall
	commentCalls     []commentCall
	reviewCalls      []reviewCall
	callOrder        []string
	createStatusErr  error
	upsertCommentErr error
	createReviewErr  error
}

type reviewCall struct {
	owner, repo string
	prNumber    int
	req         PullRequestReviewRequest
}

type statusCall struct {
	owner, repo, sha, state, desc string
}

type commentCall struct {
	owner, repo string
	prNumber    int
	body        string
}

func (f *fakePostClient) GetPullRequest(_ context.Context, _, _ string, _ int) (*PullRequestInfo, error) {
	if f.livePRErr != nil {
		return nil, f.livePRErr
	}
	return f.livePR, nil
}

func (f *fakePostClient) CreateCommitStatus(_ context.Context, owner, repo, sha, state, desc string) error {
	f.statusCalls = append(f.statusCalls, statusCall{owner, repo, sha, state, desc})
	f.callOrder = append(f.callOrder, "status:"+state)
	return f.createStatusErr
}

func (f *fakePostClient) UpsertStickyComment(_ context.Context, owner, repo string, prNumber int, body string) (int64, bool, error) {
	f.commentCalls = append(f.commentCalls, commentCall{owner, repo, prNumber, body})
	f.callOrder = append(f.callOrder, "comment")
	if f.upsertCommentErr != nil {
		return 0, false, f.upsertCommentErr
	}
	return 1, true, nil
}

func (f *fakePostClient) CreatePullRequestReview(_ context.Context, owner, repo string, prNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	f.reviewCalls = append(f.reviewCalls, reviewCall{owner, repo, prNumber, req})
	f.callOrder = append(f.callOrder, "review")
	if f.createReviewErr != nil {
		return nil, f.createReviewErr
	}
	return &PullRequestReviewResponse{ID: int64(len(f.reviewCalls))}, nil
}

func writeValidArtifacts(t *testing.T, dir, headSHA, baseSHA string, prNum int, headRepoID, baseRepoID int64) {
	t.Helper()
	metaBytes, err := MarshalMeta(PRMeta{
		Schema:     MetaSchemaVersion,
		PRNumber:   prNum,
		HeadSHA:    headSHA,
		BaseSHA:    baseSHA,
		HeadRepoID: headRepoID,
		BaseRepoID: baseRepoID,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate-meta.json"), metaBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	repBytes, err := json.Marshal(map[string]any{
		"schema":             SchemaVersion,
		"head_sha":           headSHA,
		"outcome":            OutcomeSuccess,
		"should_post":        true,
		"status_state":       "success",
		"status_description": "devcouncil pr-gate: passed",
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.json"), repBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte(StickyMarker+"\n### DevCouncil PR Gate: Passed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestValidateAndPostArtifactsHappyPath(t *testing.T) {
	headSHA := strings.Repeat("1", 40)
	baseSHA := strings.Repeat("2", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	client := &fakePostClient{
		livePR: &PullRequestInfo{
			Number:     99,
			State:      "open",
			HeadSHA:    headSHA,
			BaseSHA:    baseSHA,
			HeadRepoID: 500,
			BaseRepoID: 100,
		},
	}

	err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "success",
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(client.statusCalls) != 1 || client.statusCalls[0].state != "success" || client.statusCalls[0].sha != headSHA {
		t.Fatalf("status calls = %+v", client.statusCalls)
	}
	if len(client.commentCalls) != 1 || client.commentCalls[0].prNumber != 99 {
		t.Fatalf("comment calls = %+v", client.commentCalls)
	}
}

func TestValidateAndPostArtifactsSkippedNoOp(t *testing.T) {
	headSHA := strings.Repeat("1", 40)
	baseSHA := strings.Repeat("2", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	repBytes, _ := json.Marshal(map[string]any{
		"schema":      SchemaVersion,
		"head_sha":    headSHA,
		"outcome":     OutcomeSkipped,
		"should_post": false,
	})
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.json"), repBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	client := &fakePostClient{}
	err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "success",
	})
	if err != nil {
		t.Fatalf("skipped should return nil, got %v", err)
	}
	if len(client.statusCalls) != 0 || len(client.commentCalls) != 0 {
		t.Fatalf("skipped must not post status or comment")
	}
}

func TestValidateAndPostArtifactsFailClosedCases(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	baseSHA := strings.Repeat("b", 40)
	otherSHA := strings.Repeat("f", 40)

	cases := []struct {
		name           string
		setup          func(t *testing.T, dir string, client *fakePostClient)
		analysisResult string
		wantErrSub     string
		wantSuperseded bool
	}{
		{
			name: "missing artifact",
			setup: func(t *testing.T, dir string, _ *fakePostClient) {
				_ = os.Remove(filepath.Join(dir, "pr-gate.json"))
			},
			analysisResult: "success",
			wantErrSub:     "required artifacts",
		},
		{
			name: "symlink artifact refused",
			setup: func(t *testing.T, dir string, _ *fakePostClient) {
				target := filepath.Join(t.TempDir(), "real.md")
				_ = os.WriteFile(target, []byte(StickyMarker+"\nok\n"), 0o644)
				_ = os.Remove(filepath.Join(dir, "pr-gate.md"))
				if err := os.Symlink(target, filepath.Join(dir, "pr-gate.md")); err != nil {
					t.Skip("symlinks unsupported")
				}
			},
			analysisResult: "success",
			wantErrSub:     "required artifacts",
		},
		{
			name: "oversized markdown artifact",
			setup: func(t *testing.T, dir string, _ *fakePostClient) {
				big := StickyMarker + "\n" + strings.Repeat("a", int(MaxMarkdownArtifactBytes))
				_ = os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte(big), 0o644)
			},
			analysisResult: "success",
			wantErrSub:     "size cap",
		},
		{
			name: "wrong metadata schema",
			setup: func(t *testing.T, dir string, _ *fakePostClient) {
				b, _ := json.Marshal(map[string]any{
					"schema": "wrong/v1", "pr_number": 99, "head_sha": headSHA, "head_repo_id": 500, "base_repo_id": 100,
				})
				_ = os.WriteFile(filepath.Join(dir, "pr-gate-meta.json"), b, 0o644)
			},
			analysisResult: "success",
			wantErrSub:     "invalid metadata schema",
		},
		{
			name: "success status rejected when analysis failed",
			setup: func(t *testing.T, _ string, _ *fakePostClient) {
			},
			analysisResult: "failure",
			wantErrSub:     "analysis job did not succeed",
		},
		{
			name: "missing line 1 sticky marker",
			setup: func(t *testing.T, dir string, _ *fakePostClient) {
				_ = os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte("header\n"+StickyMarker+"\n"), 0o644)
			},
			analysisResult: "success",
			wantErrSub:     "invalid markdown report marker",
		},
		{
			name: "stale live PR head SHA",
			setup: func(t *testing.T, _ string, client *fakePostClient) {
				client.livePR.HeadSHA = otherSHA
			},
			analysisResult: "success",
			wantErrSub:     "PR #99 has a newer head commit",
			wantSuperseded: true,
		},
		{
			name: "invalid live PR head SHA",
			setup: func(t *testing.T, _ string, client *fakePostClient) {
				client.livePR.HeadSHA = "main"
			},
			analysisResult: "success",
			wantErrSub:     "does not match live PR head SHA",
		},
		{
			name: "stale live PR head SHA of another repository",
			setup: func(t *testing.T, _ string, client *fakePostClient) {
				client.livePR.HeadSHA, client.livePR.HeadRepoID = otherSHA, 777
			},
			analysisResult: "success",
			wantErrSub:     "live PR head repo ID does not match",
		},
		{
			name: "superseded but the error status could not be posted",
			setup: func(t *testing.T, _ string, client *fakePostClient) {
				client.livePR.HeadSHA, client.createStatusErr = otherSHA, errors.New("boom")
			},
			analysisResult: "success",
			wantErrSub:     "failed to post error status",
		},
		{
			name: "live PR head repo ID mismatch",
			setup: func(t *testing.T, _ string, client *fakePostClient) {
				client.livePR.HeadRepoID = 777
			},
			analysisResult: "success",
			wantErrSub:     "live PR head repo ID does not match",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)
			client := &fakePostClient{
				livePR: &PullRequestInfo{
					Number:     99,
					State:      "open",
					HeadSHA:    headSHA,
					BaseSHA:    baseSHA,
					HeadRepoID: 500,
					BaseRepoID: 100,
				},
			}
			tc.setup(t, dir, client)

			err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
				ArtifactsDir:          dir,
				Owner:                 "octo",
				Repo:                  "repo",
				BaseRepoID:            100,
				WorkflowRunHeadSHA:    headSHA,
				WorkflowRunHeadRepoID: 500,
				AnalysisResult:        tc.analysisResult,
			})
			if err == nil || !strings.Contains(err.Error(), tc.wantErrSub) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantErrSub)
			}
			if got := errors.Is(err, ErrPullRequestSuperseded); got != tc.wantSuperseded {
				t.Fatalf("superseded = %v, want %v (%v)", got, tc.wantSuperseded, err)
			}
			if len(client.statusCalls) != 1 || client.statusCalls[0].state != "error" || client.statusCalls[0].sha != headSHA {
				t.Fatalf("expected fail-closed error status on workflow_run.head_sha, got %+v", client.statusCalls)
			}
			if len(client.commentCalls) != 0 {
				t.Fatalf("fail-closed must not post PR comment, got %+v", client.commentCalls)
			}
		})
	}
}

func TestValidateAndPostArtifactsPostsScrubbedInlineReview(t *testing.T) {
	headSHA := strings.Repeat("3", 40)
	baseSHA := strings.Repeat("4", 40)
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	reviewBytes, err := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Manvi review summary " + ghpTok,
		"comments": []map[string]any{
			{
				"path":     "pkg/service.go",
				"line":     25,
				"side":     "RIGHT",
				"severity": "high",
				"persona":  "security-auditor",
				"body":     "Potential issue near " + awsKey,
			},
			{
				"path": "pkg/" + awsKey + "/leak.go",
				"line": 7,
				"body": "Dropped due to secret path",
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), reviewBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	client := &fakePostClient{
		livePR: &PullRequestInfo{
			Number:     99,
			State:      "open",
			HeadSHA:    headSHA,
			BaseSHA:    baseSHA,
			HeadRepoID: 500,
			BaseRepoID: 100,
		},
	}

	err = ValidateAndPostArtifacts(context.Background(), client, PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "success",
	})
	if err != nil {
		t.Fatalf("ValidateAndPostArtifacts: %v", err)
	}
	if len(client.reviewCalls) != 1 {
		t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
	}
	got := client.reviewCalls[0]
	if got.prNumber != 99 || got.req.CommitID != headSHA {
		t.Fatalf("unexpected review call: %+v", got)
	}
	if strings.Contains(got.req.Body, ghpTok) {
		t.Fatalf("review summary leaked secret: %q", got.req.Body)
	}
	if len(got.req.Comments) != 1 || got.req.Comments[0].Path != "pkg/service.go" {
		t.Fatalf("unexpected inline comments: %+v", got.req.Comments)
	}
	if strings.Contains(got.req.Comments[0].Body, awsKey) {
		t.Fatalf("inline comment body leaked secret: %q", got.req.Comments[0].Body)
	}
	wantOrder := []string{"comment", "review", "status:success"}
	if !reflect.DeepEqual(client.callOrder, wantOrder) {
		t.Fatalf("publish order = %v, want %v", client.callOrder, wantOrder)
	}
}

func TestValidateAndPostArtifactsReviewFailClosedBeforeWrites(t *testing.T) {
	headSHA := strings.Repeat("5", 40)
	baseSHA := strings.Repeat("6", 40)
	otherSHA := strings.Repeat("7", 40)

	cases := []struct {
		name       string
		setup      func(t *testing.T, dir string)
		scrubber   *redact.Scrubber
		wantErrSub string
	}{
		{
			name: "malformed pr-review.json",
			setup: func(t *testing.T, dir string) {
				if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), []byte("{not-valid-json"), 0o644); err != nil {
					t.Fatal(err)
				}
			},
			wantErrSub: "malformed pr-review.json",
		},
		{
			name: "oversized pr-review.json",
			setup: func(t *testing.T, dir string) {
				big := make([]byte, MaxReviewArtifactBytes+1)
				for i := range big {
					big[i] = 'a'
				}
				if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), big, 0o644); err != nil {
					t.Fatal(err)
				}
			},
			wantErrSub: "review artifact exceeded size cap",
		},
		{
			name: "symlinked pr-review.json",
			setup: func(t *testing.T, dir string) {
				target := filepath.Join(t.TempDir(), "real-review.json")
				if err := os.WriteFile(target, []byte(`{"summary":"ok"}`), 0o644); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(target, filepath.Join(dir, "pr-review.json")); err != nil {
					t.Skip("symlinks unsupported")
				}
			},
			wantErrSub: "invalid review artifact",
		},
		{
			name: "SHA-mismatched pr-review.json",
			setup: func(t *testing.T, dir string) {
				b, _ := json.Marshal(map[string]any{
					"reviewed_head_sha": otherSHA,
					"summary":           "stale review",
				})
				if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), b, 0o644); err != nil {
					t.Fatal(err)
				}
			},
			wantErrSub: "review artifact head_sha does not match",
		},
		{
			name: "unscrubbable pr-review.json",
			setup: func(t *testing.T, dir string) {
				b, _ := json.Marshal(map[string]any{
					"reviewed_head_sha": headSHA,
					"summary":           "needs strict dcredact scrubbing",
				})
				if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), b, 0o644); err != nil {
					t.Fatal(err)
				}
			},
			scrubber:   &redact.Scrubber{RequireBinary: true},
			wantErrSub: "review egress scrubbing failed",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)
			tc.setup(t, dir)

			client := &fakePostClient{
				livePR: &PullRequestInfo{
					Number:     99,
					State:      "open",
					HeadSHA:    headSHA,
					BaseSHA:    baseSHA,
					HeadRepoID: 500,
					BaseRepoID: 100,
				},
			}

			err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
				ArtifactsDir:          dir,
				Owner:                 "octo",
				Repo:                  "repo",
				BaseRepoID:            100,
				WorkflowRunHeadSHA:    headSHA,
				WorkflowRunHeadRepoID: 500,
				AnalysisResult:        "success",
				Scrubber:              tc.scrubber,
			})
			if err == nil || !strings.Contains(err.Error(), tc.wantErrSub) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantErrSub)
			}
			if len(client.commentCalls) != 0 {
				t.Fatalf("invalid pr-review.json must prevent sticky comment write, got %+v", client.commentCalls)
			}
			if len(client.reviewCalls) != 0 {
				t.Fatalf("invalid pr-review.json must prevent review write, got %+v", client.reviewCalls)
			}
			if len(client.statusCalls) != 1 || client.statusCalls[0].state != "error" || client.statusCalls[0].sha != headSHA {
				t.Fatalf("expected single fail-closed error status, got %+v", client.statusCalls)
			}
		})
	}
}

func TestValidateAndPostArtifactsReviewAPIErrorFailsClosed(t *testing.T) {
	headSHA := strings.Repeat("8", 40)
	baseSHA := strings.Repeat("9", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	reviewBytes, err := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Review summary",
		"comments": []map[string]any{
			{"path": "pkg/service.go", "line": 10, "body": "Check error"},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), reviewBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	client := &fakePostClient{
		livePR: &PullRequestInfo{
			Number:     99,
			State:      "open",
			HeadSHA:    headSHA,
			BaseSHA:    baseSHA,
			HeadRepoID: 500,
			BaseRepoID: 100,
		},
		createReviewErr: errors.New("github POST pull request review failed (HTTP 422)"),
	}

	err = ValidateAndPostArtifacts(context.Background(), client, PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "success",
	})
	if err == nil || !strings.Contains(err.Error(), "post pull request review failed") {
		t.Fatalf("err = %v, want post pull request review failed", err)
	}
	if len(client.reviewCalls) != 1 {
		t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
	}
	if len(client.statusCalls) != 1 || client.statusCalls[0].state != "error" || client.statusCalls[0].sha != headSHA {
		t.Fatalf("expected single fail-closed error status (never success), got %+v", client.statusCalls)
	}
}

func TestParseManviReviewArtifactNoDoublePrefix(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	raw, err := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Review summary",
		"comments": []map[string]any{
			{
				"path":       "pkg/auth.go",
				"line":       42,
				"side":       "RIGHT",
				"severity":   "major",
				"persona":    "security-auditor",
				"category":   "security",
				"confidence": "high",
				"quote":      `if strings.HasPrefix(origin, allowed) {`,
				"body":       "**[security-auditor · major]** Prefix check allows origin bypass.",
			},
			{
				"path":       "pkg/auth.go",
				"line":       48,
				"side":       "RIGHT",
				"severity":   "high",
				"persona":    "security-auditor",
				"category":   "security",
				"confidence": "high",
				"quote":      `if origin == "" { return true }`,
				"body":       "**[security-auditor · major]** Empty origin allowed unconditionally.",
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	req, sha, err := ParseManviReviewArtifact(raw, headSHA)
	if err != nil {
		t.Fatalf("ParseManviReviewArtifact: %v", err)
	}
	if sha != headSHA {
		t.Fatalf("reviewed_head_sha = %q, want %q", sha, headSHA)
	}
	if len(req.Comments) != 2 {
		t.Fatalf("comments = %d, want 2", len(req.Comments))
	}
	for i, c := range req.Comments {
		if strings.Contains(c.Body, "**[security-auditor") {
			t.Errorf("comment %d retained Manvi double prefix: %q", i, c.Body)
		}
		if strings.Contains(c.Body, "[major security-auditor]") || strings.Contains(c.Body, "[high security-auditor]") {
			t.Errorf("comment %d contains legacy duplicate [severity persona] prefix: %q", i, c.Body)
		}
		if !strings.HasPrefix(c.Body, "🟠 **") {
			t.Errorf("comment %d missing single clean severity header: %q", i, c.Body)
		}
		if again := SanitizeReviewMarkdown(c.Body); again != c.Body {
			t.Errorf("comment %d not idempotent under SanitizeReviewMarkdown:\n%q\nvs\n%q", i, c.Body, again)
		}
	}
}

func TestParseManviReviewArtifactSuggestedPatch(t *testing.T) {
	headSHA := strings.Repeat("b", 40)
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	raw, err := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Review summary",
		"comments": []map[string]any{
			{
				"path":            "pkg/cors.go",
				"line":            15,
				"severity":        "blocker",
				"persona":         "security-auditor",
				"category":        "security",
				"confidence":      "high",
				"quote":           `if strings.HasPrefix(origin, allowed) {`,
				"body":            "**[security-auditor · blocker]** Use exact origin comparison.",
				"suggested_patch": "if origin == allowed {",
			},
			{
				"path":            "pkg/secret.go",
				"line":            20,
				"severity":        "major",
				"persona":         "security-auditor",
				"body":            "**[security-auditor · major]** Do not hardcode key.",
				"suggested_patch": `const key = "` + awsKey + `"`,
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	req, _, err := ParseManviReviewArtifact(raw, headSHA)
	if err != nil {
		t.Fatalf("ParseManviReviewArtifact: %v", err)
	}
	if len(req.Comments) != 2 {
		t.Fatalf("comments = %d, want 2", len(req.Comments))
	}
	wantBlock := "```suggestion\nif origin == allowed {\n```"
	if !strings.Contains(req.Comments[0].Body, wantBlock) {
		t.Fatalf("comment 0 missing GitHub suggestion block:\n%s", req.Comments[0].Body)
	}
	scrubbed, err := ScrubPullRequestReviewRequest(context.Background(), req, nil)
	if err != nil {
		t.Fatalf("ScrubPullRequestReviewRequest: %v", err)
	}
	if !strings.Contains(scrubbed.Comments[0].Body, wantBlock) {
		t.Fatalf("scrubbed comment 0 lost GitHub suggestion block:\n%s", scrubbed.Comments[0].Body)
	}
	if strings.Contains(req.Comments[1].Body, awsKey) {
		t.Fatalf("comment 1 leaked secret in suggested_patch: %q", req.Comments[1].Body)
	}
	if strings.Contains(req.Comments[1].Body, "```suggestion") {
		t.Fatalf("comment 1 should omit redacted suggestion block: %q", req.Comments[1].Body)
	}
}

// GitHub's commit button replaces only the commented line, so a patch gets one
// only when it is sure to replace exactly that line.
func TestSuggestedPatchIsCommittableOnlyForOneLine(t *testing.T) {
	headSHA := strings.Repeat("c", 40)
	for name, tc := range map[string]struct {
		quote, patch, side string
		button, shown      bool
	}{
		"one line for one":       {"if a {", "if b {", "RIGHT", true, true},
		"side not given":         {"if a {", "if b {", "", true, true},
		"list item for another":  {"- name: a", "- name: b", "RIGHT", true, true},
		"several lines quoted":   {"if a {\n\treturn", "if b {", "RIGHT", false, true},
		"several lines in patch": {"if a {", "if b {\n\treturn\n}", "RIGHT", false, true},
		"nothing quoted":         {"", "if b {", "RIGHT", false, true},
		"a removed line":         {"if a {", "if b {", "left", false, true},
		"one line of a diff":     {"if a {", "+if b {", "RIGHT", false, true},
		"a whole diff":           {"if a {", "@@ -1 +1 @@\n-if a {\n+if b {", "RIGHT", false, true},
		"changed by cleaning":    {"<p>", "<p><!-- x --></p>", "RIGHT", false, false},
		"blank":                  {"if a {", " \n", "RIGHT", false, false},
	} {
		t.Run(name, func(t *testing.T) {
			raw, err := json.Marshal(map[string]any{"reviewed_head_sha": headSHA, "comments": []map[string]any{{
				"path": "a.go", "line": 3, "side": tc.side, "quote": tc.quote, "body": "Wrong check.", "suggested_patch": tc.patch,
			}}})
			if err != nil {
				t.Fatal(err)
			}
			req, _, err := ParseManviReviewArtifact(raw, headSHA)
			if err != nil {
				t.Fatal(err)
			}
			once, err := ScrubPullRequestReviewRequest(context.Background(), req, nil)
			if err != nil {
				t.Fatal(err)
			}
			twice, err := ScrubPullRequestReviewRequest(context.Background(), once, nil)
			if err != nil {
				t.Fatal(err)
			}
			if once.Comments[0].Body != twice.Comments[0].Body {
				t.Errorf("a second scrub changed it:\n%s\n---\n%s", once.Comments[0].Body, twice.Comments[0].Body)
			}
			for stage, body := range map[string]string{"parsed": req.Comments[0].Body, "scrubbed": once.Comments[0].Body} {
				if got := strings.Contains(body, "```suggestion"); got != tc.button {
					t.Errorf("%s: commit button = %v, want %v:\n%s", stage, got, tc.button, body)
				}
				if got := strings.Count(body, "```\n"+tc.patch+"\n```") + strings.Count(body, "```suggestion\n"+tc.patch+"\n```"); (got == 1) != tc.shown {
					t.Errorf("%s: patch shown %d times, want shown = %v:\n%s", stage, got, tc.shown, body)
				}
			}
		})
	}
}
