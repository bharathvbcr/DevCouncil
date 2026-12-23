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
	owner, repo, sha, context, state, desc string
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
	f.statusCalls = append(f.statusCalls, statusCall{owner, repo, sha, StatusContext, state, desc})
	f.callOrder = append(f.callOrder, "status:"+StatusContext+":"+state)
	return f.createStatusErr
}

func (f *fakePostClient) CreateCommitStatusWithContext(_ context.Context, owner, repo, sha, statusContext, state, desc string) error {
	f.statusCalls = append(f.statusCalls, statusCall{owner, repo, sha, statusContext, state, desc})
	f.callOrder = append(f.callOrder, "status:"+statusContext+":"+state)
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
			wantErrSub:     "does not match live PR head SHA",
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
	// Verify sticky comment is posted before devcouncil/pr-gate status, and
	// devcouncil/manvi-review status is posted last, after inline review.
	wantOrder := []string{
		"comment",
		"status:" + StatusContext + ":success",
		"review",
		"status:" + ManviReviewStatusContext + ":success",
	}
	if !reflect.DeepEqual(client.callOrder, wantOrder) {
		t.Fatalf("callOrder = %v, want %v", client.callOrder, wantOrder)
	}
}

func TestValidateAndPostArtifactsManviReviewStatusFailureKeepsStaticGateGreen(t *testing.T) {
	headSHA := strings.Repeat("5", 40)
	baseSHA := strings.Repeat("6", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	statusBytes, err := MarshalReviewStatus(PRReviewStatus{
		Schema:            ReviewStatusSchemaVersion,
		HeadSHA:           headSHA,
		Outcome:           OutcomeError,
		StatusState:       "error",
		StatusDescription: "devcouncil manvi-review: review execution failed",
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-review-status.json"), statusBytes, 0o644); err != nil {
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

	// Analysis job exited non-zero because manvi-review failed, while static gate passed.
	err = ValidateAndPostArtifacts(context.Background(), client, PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "failure",
		ManviReviewEnabled:    true,
	})
	if err != nil {
		t.Fatalf("ValidateAndPostArtifacts: %v", err)
	}
	if len(client.reviewCalls) != 0 {
		t.Fatalf("expected 0 review calls on review error, got %d", len(client.reviewCalls))
	}
	if len(client.statusCalls) != 2 {
		t.Fatalf("statusCalls = %+v, want 2", client.statusCalls)
	}
	if client.statusCalls[0].context != StatusContext || client.statusCalls[0].state != "success" {
		t.Fatalf("first status = %+v, want %s success", client.statusCalls[0], StatusContext)
	}
	if client.statusCalls[1].context != ManviReviewStatusContext || client.statusCalls[1].state != "error" {
		t.Fatalf("second status = %+v, want %s error", client.statusCalls[1], ManviReviewStatusContext)
	}
}

func TestValidateAndPostArtifactsStickyCommentErrorFailsClosed(t *testing.T) {
	headSHA := strings.Repeat("8", 40)
	baseSHA := strings.Repeat("9", 40)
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
		upsertCommentErr: errors.New("github POST comment failed (HTTP 500)"),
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
	if err == nil || !strings.Contains(err.Error(), "upsert sticky comment failed") {
		t.Fatalf("err = %v, want upsert sticky comment failed", err)
	}
	if len(client.statusCalls) != 1 || client.statusCalls[0].context != StatusContext || client.statusCalls[0].state != "error" {
		t.Fatalf("expected single fail-closed error status on %s, got %+v", StatusContext, client.statusCalls)
	}
}

func TestValidateAndPostArtifactsManviReviewFailClosedCases(t *testing.T) {
	headSHA := strings.Repeat("7", 40)
	baseSHA := strings.Repeat("8", 40)
	otherSHA := strings.Repeat("9", 40)

	writeReviewStatus := func(t *testing.T, dir, sha string) {
		t.Helper()
		b, err := MarshalReviewStatus(PRReviewStatus{
			Schema:            ReviewStatusSchemaVersion,
			HeadSHA:           sha,
			Outcome:           OutcomeSuccess,
			StatusState:       "success",
			StatusDescription: "devcouncil manvi-review: review completed",
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review-status.json"), b, 0o644); err != nil {
			t.Fatal(err)
		}
	}

	writeValidReview := func(t *testing.T, dir, sha string) {
		t.Helper()
		b, err := json.Marshal(map[string]any{
			"reviewed_head_sha": sha,
			"summary":           "Manvi review summary",
			"comments": []map[string]any{
				{"path": "pkg/a.go", "line": 3, "body": "Check error"},
			},
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), b, 0o644); err != nil {
			t.Fatal(err)
		}
	}

	cases := []struct {
		name           string
		setup          func(t *testing.T, dir string, client *fakePostClient, cfg *PostConfig)
		wantErrSub     string
		wantReviewCall bool
	}{
		{
			name: "invalid pr-review.json posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
				if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), []byte("{not-json"), 0o644); err != nil {
					t.Fatal(err)
				}
			},
			wantErrSub: "malformed pr-review.json",
		},
		{
			name: "oversized pr-review.json posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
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
			name: "symlinked pr-review.json posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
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
			name: "mismatched pr-review.json head SHA posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
				writeValidReview(t, dir, otherSHA)
			},
			wantErrSub: "review artifact head_sha does not match",
		},
		{
			name: "mismatched pr-review-status.json head SHA posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, otherSHA)
				writeValidReview(t, dir, headSHA)
			},
			wantErrSub: "review status head_sha does not match",
		},
		{
			name: "scrubbing error with RequireBinary posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, _ *fakePostClient, cfg *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
				writeValidReview(t, dir, headSHA)
				cfg.Scrubber = &redact.Scrubber{RequireBinary: true}
			},
			wantErrSub: "egress scrubbing failed",
		},
		{
			name: "CreatePullRequestReview API error posts error to devcouncil/manvi-review",
			setup: func(t *testing.T, dir string, client *fakePostClient, _ *PostConfig) {
				writeReviewStatus(t, dir, headSHA)
				writeValidReview(t, dir, headSHA)
				client.createReviewErr = errors.New("github POST pull request review failed (HTTP 422)")
			},
			wantErrSub:     "failed to post pull request review",
			wantReviewCall: true,
		},
		{
			name: "missing pr-review-status.json when manvi-review enabled posts error",
			setup: func(t *testing.T, _ string, _ *fakePostClient, cfg *PostConfig) {
				cfg.ManviReviewEnabled = true
			},
			wantErrSub: "missing pr-review-status.json",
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
			cfg := PostConfig{
				ArtifactsDir:          dir,
				Owner:                 "octo",
				Repo:                  "repo",
				BaseRepoID:            100,
				WorkflowRunHeadSHA:    headSHA,
				WorkflowRunHeadRepoID: 500,
				AnalysisResult:        "success",
			}
			tc.setup(t, dir, client, &cfg)

			err := ValidateAndPostArtifacts(context.Background(), client, cfg)
			if err == nil || !strings.Contains(err.Error(), tc.wantErrSub) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantErrSub)
			}
			if tc.wantReviewCall {
				if len(client.reviewCalls) != 1 {
					t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
				}
			} else if len(client.reviewCalls) != 0 {
				t.Fatalf("must not post inline review on validation/scrub error, got %+v", client.reviewCalls)
			}
			if len(client.statusCalls) != 2 {
				t.Fatalf("statusCalls = %+v, want 2 (pr-gate + manvi-review)", client.statusCalls)
			}
			if client.statusCalls[0].context != StatusContext || client.statusCalls[0].state != "success" {
				t.Fatalf("first status = %+v, want %s success", client.statusCalls[0], StatusContext)
			}
			if client.statusCalls[1].context != ManviReviewStatusContext || client.statusCalls[1].state != "error" {
				t.Fatalf("second status = %+v, want %s error", client.statusCalls[1], ManviReviewStatusContext)
			}
		})
	}
}

func TestValidateAndPostArtifacts_ManviReviewFailurePostsInlineReviewAndFailureStatus(t *testing.T) {
	dir := t.TempDir()
	headSHA := strings.Repeat("a", 40)
	baseSHA := strings.Repeat("b", 40)
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	statusBytes, err := MarshalReviewStatus(PRReviewStatus{
		Schema:            ReviewStatusSchemaVersion,
		HeadSHA:           headSHA,
		Outcome:           OutcomeFailure,
		StatusState:       "failure",
		StatusDescription: "devcouncil manvi-review: manvi review requires changes",
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-review-status.json"), statusBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	revBytes, err := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Blocking finding in enforce mode",
		"comments": []map[string]any{
			{"path": "pkg/app.go", "line": 4, "body": "Fix nil check", "severity": "error"},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), revBytes, 0o644); err != nil {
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
	cfg := PostConfig{
		ArtifactsDir:          dir,
		Owner:                 "octo",
		Repo:                  "repo",
		BaseRepoID:            100,
		WorkflowRunHeadSHA:    headSHA,
		WorkflowRunHeadRepoID: 500,
		AnalysisResult:        "failure",
		ManviReviewEnabled:    true,
	}

	if err := ValidateAndPostArtifacts(context.Background(), client, cfg); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if len(client.reviewCalls) != 1 {
		t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
	}
	if len(client.statusCalls) != 2 {
		t.Fatalf("statusCalls = %+v, want 2", client.statusCalls)
	}
	if client.statusCalls[0].context != StatusContext || client.statusCalls[0].state != "success" {
		t.Fatalf("first status = %+v, want %s success", client.statusCalls[0], StatusContext)
	}
	if client.statusCalls[1].context != ManviReviewStatusContext || client.statusCalls[1].state != "failure" {
		t.Fatalf("second status = %+v, want %s failure", client.statusCalls[1], ManviReviewStatusContext)
	}
}
