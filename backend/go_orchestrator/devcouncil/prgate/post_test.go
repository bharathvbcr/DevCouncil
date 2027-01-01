package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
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
		"schema":   ReviewSchemaVersion,
		"head_sha": headSHA,
		"event":    "COMMENT",
		"body":     "Manvi review summary " + ghpTok,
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
					"schema":   ReviewSchemaVersion,
					"head_sha": otherSHA,
					"event":    "COMMENT",
					"body":     "stale review",
					"comments": []any{},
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
					"schema":   ReviewSchemaVersion,
					"head_sha": headSHA,
					"event":    "COMMENT",
					"body":     "needs strict dcredact scrubbing",
					"comments": []any{},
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
		"schema":   ReviewSchemaVersion,
		"head_sha": headSHA,
		"event":    "COMMENT",
		"body":     "Review summary",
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
		"schema":   ReviewSchemaVersion,
		"head_sha": headSHA,
		"event":    "COMMENT",
		"body":     "Review summary",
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
		"schema":   ReviewSchemaVersion,
		"head_sha": headSHA,
		"event":    "COMMENT",
		"body":     "Review summary",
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
				"suggested_patch": "\tif origin == allowed {",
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
	req, _, err := ParseManviReviewArtifactWithSource(raw, headSHA, func(path string, line int) string {
		if path != "pkg/cors.go" || line != 15 {
			t.Errorf("looked up %s:%d", path, line)
		}
		return "\tif strings.HasPrefix(origin, allowed) {"
	})
	if err != nil {
		t.Fatalf("ParseManviReviewArtifactWithSource: %v", err)
	}
	if len(req.Comments) != 2 {
		t.Fatalf("comments = %d, want 2", len(req.Comments))
	}
	wantBlock := "```suggestion\n\tif origin == allowed {\n```"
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

// GitHub's commit button replaces only the commented line, whole, so a patch gets
// one only when the source shows that it replaces exactly that line. A patch
// without a button must still be shown as it was suggested.
func TestSuggestedPatchBlocks(t *testing.T) {
	headSHA := strings.Repeat("c", 40)
	key := "AKIA" + "IOSFODNN7EXAMPLE"
	button := func(code string) string { return "```suggestion\n" + code + "\n```" }
	plain := func(code string) string { return "by hand:\n\n```\n" + code + "\n```" }
	for name, tc := range map[string]struct {
		source, quote, patch, side string
		want                       string // "" if the patch must be dropped
	}{
		"one line for one":        {"if a {", "if a {", "if b {", "RIGHT", button("if b {")},
		"side not given":          {"if a {", "if a {", "if b {", "", button("if b {")},
		"list item for another":   {"- name: a", "- name: a", "- name: b", "RIGHT", button("- name: b")},
		"indented":                {"    if a == b:", "    if a == b:", "    if same(a, b):", "RIGHT", button("    if same(a, b):")},
		"indented, trimmed quote": {"    if a == b:", "if a == b:", "    if same(a, b):", "RIGHT", button("    if same(a, b):")},
		"tab":                     {"\tif a {", "if a {", "\tif b {", "RIGHT", button("\tif b {")},
		"trailing newline":        {"\tif a {", "\tif a {\n", "\tif b {\n", "RIGHT", button("\tif b {")},
		"CRLF patch":              {"\tif a {", "\tif a {", "\tif b {\r\n", "RIGHT", button("\tif b {")},
		"trailing spaces":         {"a", "a", "b  ", "RIGHT", button("b  ")},
		"CRLF source":             {"if a {\r", "if a {", "if b {", "RIGHT", plain("if b {")},
		"de-indented":             {"    if a == b:", "    if a == b:", "if same(a, b):", "RIGHT", plain("if same(a, b):")},
		"spaces for a tab":        {"\tif a {", "if a {", "    if b {", "RIGHT", plain("    if b {")},
		"part of the line":        {"if strings.HasPrefix(a, b) {", "HasPrefix(a, b)", "a == b", "RIGHT", plain("a == b")},
		"another line":            {"return nil", "if a {", "if b {", "RIGHT", plain("if b {")},
		"source not known":        {"", "\tif a {", "\tif b {", "RIGHT", plain("\tif b {")},
		"several lines quoted":    {"if a {", "if a {\n\treturn", "if b {", "RIGHT", plain("if b {")},
		"several lines in patch":  {"\tif a {", "\tif a {", "\tif b {\n\t\treturn\n\t}", "RIGHT", plain("\tif b {\n\t\treturn\n\t}")},
		"several CRLF lines":      {"\tif a {", "\tif a {", "\tif b {\r\n\t}\r\n", "RIGHT", plain("\tif b {\n\t}")},
		"nothing quoted":          {"if a {", "", "if b {", "RIGHT", plain("if b {")},
		"a removed line":          {"if a {", "if a {", "if b {", "left", plain("if b {")},
		"one line of a diff":      {"if a {", "if a {", "+if b {", "RIGHT", plain("+if b {")},
		"a whole diff":            {"if a {", "if a {", "@@ -1 +1 @@\n-if a {\n+if b {", "RIGHT", plain("@@ -1 +1 @@\n-if a {\n+if b {")},
		"HTML and a mention":      {"<p>", "<p>", "<b>@name &#64; #1</b>", "RIGHT", button("<b>@name &#64; #1</b>")},
		"an HTML comment":         {"<p>", "<p>", "<p><!-- x --></p>", "RIGHT", "by hand (with no space in `<! --`):\n\n```\n<p><! -- x --></p>\n```"},
		"a fence":                 {"a", "a", "```suggestion\nb\n```\n@name", "RIGHT", "by hand:\n\n````\n```suggestion\nb\n```\n@name\n````"},
		"an unclosed fence":       {"````go", "````go", "````sh", "RIGHT", "`````suggestion\n````sh\n`````"},
		"a tilde fence":           {"a", "a", "~~~\nb", "RIGHT", plain("~~~\nb")},
		"blank":                   {"if a {", "if a {", " \n", "RIGHT", ""},
		"a secret":                {"\tk := v", "\tk := v", "\tk := `" + key + "`", "RIGHT", ""},
		"a covered secret":        {"\tk := v", "\tk := v", "\tk := " + key[:9] + "<!-- x -->" + key[9:], "RIGHT", ""},
		"a secret in a fence":     {"a", "a", "```\n" + key[:9] + "<!-- x -->" + key[9:] + "\n```", "RIGHT", ""},
		"a secret with entities":  {"a", "a", "\tk := &#65;" + key[1:], "RIGHT", ""},
		"a secret, split":         {"a", "a", "\tk := " + key[:9] + "\u200b" + key[9:], "RIGHT", ""},
		"bidi":                    {"a", "a", "b \u202e c", "RIGHT", ""},
		"a control character":     {"a", "a", "b \x1b[8m c", "RIGHT", ""},
		"too long":                {"a", "a", strings.Repeat("b", maxInlineSuggestionBytes+1), "RIGHT", ""},
	} {
		t.Run(name, func(t *testing.T) {
			var logged bytes.Buffer
			previous := slog.Default()
			slog.SetDefault(slog.New(slog.NewTextHandler(&logged, nil)))
			defer slog.SetDefault(previous)

			raw, err := json.Marshal(map[string]any{"schema": ReviewSchemaVersion, "head_sha": headSHA, "event": "COMMENT", "comments": []map[string]any{{
				"path": "a.go", "line": 3, "side": tc.side, "quote": tc.quote, "body": "Wrong check.", "suggested_patch": tc.patch,
			}}})
			if err != nil {
				t.Fatal(err)
			}
			req, _, err := ParseManviReviewArtifactWithSource(raw, headSHA, func(string, int) string { return tc.source })
			if err != nil {
				t.Fatal(err)
			}
			if got := strings.Contains(logged.String(), "suggested patch dropped"); got != (tc.want == "") {
				t.Errorf("logged a dropped patch = %v:\n%s", got, logged.String())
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
			// The final scrub must not count on the parser having cleaned the patch.
			logged.Reset()
			direct, err := ScrubPullRequestReviewRequest(context.Background(), PullRequestReviewRequest{
				CommitID: headSHA,
				Comments: []PullRequestReviewComment{{
					Path: "a.go", Line: 3, Body: "Wrong check.",
					SuggestedPatch: tc.patch, SuggestionApplies: req.Comments[0].SuggestionApplies,
				}},
			}, nil)
			if err != nil {
				t.Fatal(err)
			}
			if got := strings.Contains(logged.String(), "suggested patch dropped"); got != (tc.want == "") {
				t.Errorf("the final scrub logged a dropped patch = %v:\n%s", got, logged.String())
			}
			if strings.Contains(logged.String(), key[9:]) {
				t.Errorf("the log repeats the secret:\n%s", logged.String())
			}
			for stage, body := range map[string]string{
				"parsed": req.Comments[0].Body, "scrubbed": once.Comments[0].Body, "only scrubbed": direct.Comments[0].Body,
			} {
				if tc.want == "" {
					if strings.Contains(body, "```") || strings.Contains(body, "by hand") || strings.Contains(body, key[9:]) {
						t.Errorf("%s: the patch was not dropped:\n%s", stage, body)
					}
				} else if strings.Count(body, tc.want) != 1 {
					t.Errorf("%s: want one\n%s\nin:\n%s", stage, tc.want, body)
				}
			}
		})
	}
}

// The final scrubber knows more secrets than the parser's built-in patterns, and
// then has to take the patch back out of a comment that already shows it.
func TestFinalScrubDropsRenderedPatch(t *testing.T) {
	testsupport.RequireShellFakes(t)
	headSHA := strings.Repeat("c", 40)
	// Stands in for dcredact: it masks one word, and leaves the length alone.
	bin := filepath.Join(t.TempDir(), "dcredact")
	script := `#!/bin/sh
text=$(sed -e 's/^{"text"://' -e 's/}$//' -e 's/hunter/xxxxxx/g')
bare=${text#?}
size=$(printf '%b' "${bare%?}" | wc -c)
printf '{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":true,"input_bytes":%d,"output_bytes":%d,"text":%s}' "$size" "$size" "$text"
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	scrubber := &redact.Scrubber{Client: redact.New(bin), RequireBinary: true}
	for word, shown := range map[string]bool{"hunter": false, "public": true} {
		raw := []byte(`{"schema":"` + ReviewSchemaVersion + `","head_sha":"` + headSHA + `","event":"COMMENT","comments":[{"path":"a.go","line":3,"quote":"x","body":"Wrong.","persona":"p","suggested_patch":"\tuse ` + word + `\n"}]}`)
		req, _, err := ParseManviReviewArtifact(raw, headSHA)
		if err != nil {
			t.Fatal(err)
		}
		block := "```\n\tuse " + word + "\n```"
		if !strings.Contains(req.Comments[0].Body, block) {
			t.Fatalf("patch not rendered:\n%s", req.Comments[0].Body)
		}
		scrubbed, err := ScrubPullRequestReviewRequest(context.Background(), req, scrubber)
		if err != nil {
			t.Fatal(err)
		}
		c := scrubbed.Comments[0]
		if !strings.Contains(c.Body, "Wrong.") || strings.Contains(c.Body, block) != shown ||
			strings.Contains(c.Body, "by hand") != shown || (c.SuggestedPatch != "") != shown {
			t.Errorf("%s: patch %q shown, want %v:\n%s", word, c.SuggestedPatch, shown, c.Body)
		}
	}
}

func TestValidateAndPostArtifactsScrubsCommentAndStatus(t *testing.T) {
	headSHA := strings.Repeat("d", 40)
	baseSHA := strings.Repeat("e", 40)
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

	repBytes, err := json.Marshal(map[string]any{
		"schema":             SchemaVersion,
		"head_sha":           headSHA,
		"outcome":            OutcomeFailure,
		"should_post":        true,
		"status_state":       "failure",
		"status_description": "devcouncil pr-gate: blocked near " + awsKey,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.json"), repBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	md := StickyMarker + "\n### DevCouncil PR Gate: Blocked\n\nLeaked token: " + ghpTok + "\n"
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte(md), 0o644); err != nil {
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
	if len(client.commentCalls) != 1 {
		t.Fatalf("commentCalls = %d, want 1", len(client.commentCalls))
	}
	if strings.Contains(client.commentCalls[0].body, ghpTok) {
		t.Fatalf("sticky comment leaked secret: %q", client.commentCalls[0].body)
	}
	if !strings.HasPrefix(client.commentCalls[0].body, StickyMarker+"\n") {
		t.Fatalf("sticky comment lost marker: %q", client.commentCalls[0].body)
	}
	if len(client.statusCalls) != 1 {
		t.Fatalf("statusCalls = %d, want 1", len(client.statusCalls))
	}
	if strings.Contains(client.statusCalls[0].desc, awsKey) {
		t.Fatalf("commit status description leaked secret: %q", client.statusCalls[0].desc)
	}
	wantOrder := []string{"comment", "status:failure"}
	if !reflect.DeepEqual(client.callOrder, wantOrder) {
		t.Fatalf("publish order = %v, want %v", client.callOrder, wantOrder)
	}
}

func TestValidateAndPostArtifactsCommentAndStatusScrubberFailClosed(t *testing.T) {
	headSHA := strings.Repeat("f", 40)
	baseSHA := strings.Repeat("1", 40)

	t.Run("fails closed before any write when scrubber fails without pr-review.json", func(t *testing.T) {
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
			Scrubber:              &redact.Scrubber{RequireBinary: true},
		})
		if err == nil || !strings.Contains(err.Error(), "markdown egress scrubbing failed") {
			t.Fatalf("err = %v, want markdown egress scrubbing failed", err)
		}
		if len(client.commentCalls) != 0 {
			t.Fatalf("scrubber failure must prevent sticky comment write, got %+v", client.commentCalls)
		}
		if len(client.reviewCalls) != 0 {
			t.Fatalf("scrubber failure must prevent review write, got %+v", client.reviewCalls)
		}
		if len(client.statusCalls) != 1 || client.statusCalls[0].state != "error" || client.statusCalls[0].sha != headSHA {
			t.Fatalf("expected single fail-closed error status, got %+v", client.statusCalls)
		}
	})

	t.Run("real GitHubClient posts only a fixed error status", func(t *testing.T) {
		dir := t.TempDir()
		writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)

		var writeCalls []string
		var posted map[string]string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/pulls/99" {
				_ = json.NewEncoder(w).Encode(map[string]any{
					"number": 99,
					"state":  "open",
					"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 500}},
					"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
				})
				return
			}
			writeCalls = append(writeCalls, r.Method+" "+r.URL.Path)
			_ = json.NewDecoder(r.Body).Decode(&posted)
			w.WriteHeader(http.StatusCreated)
		}))
		defer srv.Close()

		failScrubber := &redact.Scrubber{RequireBinary: true}
		client := &GitHubClient{
			APIBase:  srv.URL,
			Token:    "ghs_test",
			Scrubber: failScrubber,
		}

		err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir:          dir,
			Owner:                 "octo",
			Repo:                  "repo",
			BaseRepoID:            100,
			WorkflowRunHeadSHA:    headSHA,
			WorkflowRunHeadRepoID: 500,
			AnalysisResult:        "success",
			Scrubber:              failScrubber,
		})
		if err == nil || !strings.Contains(err.Error(), "markdown egress scrubbing failed") || strings.Contains(err.Error(), "also failed to post error status") {
			t.Fatalf("err = %v, want the markdown scrubbing failure only", err)
		}
		if want := []string{"POST /repos/octo/repo/statuses/" + headSHA}; !reflect.DeepEqual(writeCalls, want) {
			t.Fatalf("GitHub writes = %v, want %v", writeCalls, want)
		}
		if posted["state"] != "error" || posted["description"] != withheldStatusDescription {
			t.Fatalf("posted %v, want the fixed error", posted)
		}
	})
}

// A job cancelled before the result is posted must not leave the commit with an
// older success, also when no dcredact is set and redaction itself goes on.
func TestCancelledPostStillSetsErrorStatus(t *testing.T) {
	headSHA, baseSHA := strings.Repeat("c", 40), strings.Repeat("b", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)
	for _, tc := range []struct{ request, want string }{
		{"GET /repos/octo/repo/pulls/99", "devcouncil pr-gate: failed to verify live pull request"},
		{"GET /repos/octo/repo/issues/99/comments", "devcouncil pr-gate: upsert sticky comment failed"},
		{"POST /repos/octo/repo/issues/99/comments", "devcouncil pr-gate: upsert sticky comment failed"},
	} {
		ctx, cancel := context.WithCancel(t.Context())
		var mu sync.Mutex
		var posted []string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch request := r.Method + " " + r.URL.Path; {
			case request == tc.request:
				_, _ = io.Copy(io.Discard, r.Body) // or the server does not see the client go
				cancel()
				<-r.Context().Done()
			case request == "GET /repos/octo/repo/pulls/99":
				_ = json.NewEncoder(w).Encode(map[string]any{
					"number": 99,
					"state":  "open",
					"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 500}},
					"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
				})
			case r.Method == http.MethodGet:
				_, _ = w.Write([]byte("[]"))
			default:
				var payload struct{ State, Description string }
				_ = json.NewDecoder(r.Body).Decode(&payload)
				mu.Lock()
				posted = append(posted, payload.State+" "+payload.Description)
				mu.Unlock()
				w.WriteHeader(http.StatusCreated)
			}
		}))
		err := ValidateAndPostArtifacts(ctx, &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}, PostConfig{
			ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
		})
		cancel()
		srv.Close()
		if err == nil || err.Error() != tc.want || !reflect.DeepEqual(posted, []string{"error " + tc.want}) {
			t.Errorf("cancelled at %s: %v; posted %q", tc.request, err, posted)
		}
	}
}

// Every redaction starts a dcredact process, so the comment and the status are
// redacted once each. A client with another scrubber still applies its own.
func TestValidateAndPostArtifactsRedactsOnce(t *testing.T) {
	testsupport.RequireShellFakes(t)
	headSHA, baseSHA := strings.Repeat("c", 40), strings.Repeat("b", 40)
	// Stands in for dcredact: it counts its runs and masks one word, and leaves
	// the length alone.
	newScrubber := func(word string) (*redact.Scrubber, func() int) {
		bin := filepath.Join(t.TempDir(), "dcredact")
		script := `#!/bin/sh
echo run >> "$0.runs"
text=$(sed -e 's/^{"text"://' -e 's/}$//' -e 's/\\u003c/</g' -e 's/\\u003e/>/g' -e 's/` + word + `/xxxxxx/g')
bare=${text#?}
size=$(printf '%b' "${bare%?}" | wc -c)
printf '{"ok":true,"id":"dcredact","component":"dc-redact","schema_version":1,"redaction_ran":true,"input_bytes":%d,"output_bytes":%d,"text":%s}' "$size" "$size" "$text"
`
		if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
		return &redact.Scrubber{Client: redact.New(bin), RequireBinary: true}, func() int {
			raw, err := os.ReadFile(bin + ".runs")
			if err != nil && !errors.Is(err, os.ErrNotExist) {
				t.Fatal(err)
			}
			return strings.Count(string(raw), "run")
		}
	}

	dir := t.TempDir()
	writeValidArtifacts(t, dir, headSHA, baseSHA, 99, 500, 100)
	rep, err := json.Marshal(map[string]any{
		"schema": SchemaVersion, "head_sha": headSHA, "outcome": OutcomeFailure, "should_post": true,
		"status_state": "failure", "status_description": "blocked by hunter and public",
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.json"), rep, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pr-gate.md"), []byte(StickyMarker+"\nfound hunter and public\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	var comment, status string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var payload struct{ Body, Description string }
		switch {
		case r.URL.Path == "/repos/octo/repo/pulls/99":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"number": 99,
				"state":  "open",
				"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 500}},
				"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
			})
			return
		case r.Method == http.MethodGet:
			_, _ = w.Write([]byte("[]"))
			return
		}
		_ = json.NewDecoder(r.Body).Decode(&payload)
		comment, status = comment+payload.Body, status+payload.Description
		w.WriteHeader(http.StatusCreated)
		_, _ = w.Write([]byte(`{"id":1}`))
	}))
	defer srv.Close()

	// A client that looks for another marker must not post this report under it.
	comment, status = "", ""
	err = ValidateAndPostArtifacts(t.Context(), &GitHubClient{APIBase: srv.URL, Token: "ghs_test", Marker: "<!-- devcouncil:other -->"}, PostConfig{
		ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
		WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
	})
	if err == nil || comment != "" || status != "devcouncil pr-gate: upsert sticky comment failed" {
		t.Errorf("another marker: %v; posted comment %q and status %q", err, comment, status)
	}

	early, earlyRuns := newScrubber("hunter")
	other, otherRuns := newScrubber("public")
	for _, tc := range []struct {
		name                 string
		client               *redact.Scrubber
		wantEarly, wantOther int
		want                 string
	}{
		{"same scrubber", early, 2, 0, "xxxxxx and public"},
		{"another scrubber", other, 2, 2, "xxxxxx and xxxxxx"},
	} {
		comment, status = "", ""
		wasEarly, wasOther := earlyRuns(), otherRuns()
		err := ValidateAndPostArtifacts(t.Context(), &GitHubClient{APIBase: srv.URL, Token: "ghs_test", Scrubber: tc.client}, PostConfig{
			ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success", Scrubber: early,
		})
		if err != nil {
			t.Fatalf("%s: %v", tc.name, err)
		}
		if a, b := earlyRuns()-wasEarly, otherRuns()-wasOther; a != tc.wantEarly || b != tc.wantOther {
			t.Errorf("%s: %d and %d redactions, want %d and %d", tc.name, a, b, tc.wantEarly, tc.wantOther)
		}
		if comment != StickyMarker+"\nfound "+tc.want+"\n" || status != "blocked by "+tc.want {
			t.Errorf("%s: posted comment %q and status %q", tc.name, comment, status)
		}
	}
}

func TestValidateAndPostArtifactsPRReviewV1Contract(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	baseSHA := strings.Repeat("b", 40)

	t.Run("summary_only_manvi_action_artifact_posts_review", func(t *testing.T) {
		dir := t.TempDir()
		writeValidArtifacts(t, dir, headSHA, baseSHA, 42, 500, 100)
		reviewBytes, err := json.Marshal(map[string]any{
			"schema":   "devcouncil.pr_review/v1",
			"head_sha": headSHA,
			"event":    "COMMENT",
			"body":     "Summary-only review from Manvi action.",
			"comments": []any{},
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), reviewBytes, 0o644); err != nil {
			t.Fatal(err)
		}
		client := &fakePostClient{
			livePR: &PullRequestInfo{Number: 42, State: "open", HeadSHA: headSHA, BaseSHA: baseSHA, HeadRepoID: 500, BaseRepoID: 100},
		}
		if err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
		}); err != nil {
			t.Fatalf("ValidateAndPostArtifacts: %v", err)
		}
		if len(client.reviewCalls) != 1 {
			t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
		}
		got := client.reviewCalls[0].req
		if got.Event != "COMMENT" {
			t.Fatalf("event = %q, want COMMENT", got.Event)
		}
		if got.Body != "Summary-only review from Manvi action." {
			t.Fatalf("body = %q, want summary-only review text", got.Body)
		}
		if len(got.Comments) != 0 {
			t.Fatalf("comments = %d, want 0", len(got.Comments))
		}
	})

	t.Run("request_changes_event_is_posted_as_comment", func(t *testing.T) {
		dir := t.TempDir()
		writeValidArtifacts(t, dir, headSHA, baseSHA, 42, 500, 100)
		reviewBytes, err := json.Marshal(map[string]any{
			"schema":   "devcouncil.pr_review/v1",
			"head_sha": headSHA,
			"event":    "REQUEST_CHANGES",
			"body":     "Blocking security issue found.",
			"comments": []map[string]any{
				{"path": "pkg/auth.go", "line": 12, "side": "RIGHT", "body": "Validate token signature."},
			},
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), reviewBytes, 0o644); err != nil {
			t.Fatal(err)
		}
		client := &fakePostClient{
			livePR: &PullRequestInfo{Number: 42, State: "open", HeadSHA: headSHA, BaseSHA: baseSHA, HeadRepoID: 500, BaseRepoID: 100},
		}
		if err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
		}); err != nil {
			t.Fatalf("ValidateAndPostArtifacts: %v", err)
		}
		if len(client.reviewCalls) != 1 {
			t.Fatalf("reviewCalls = %d, want 1", len(client.reviewCalls))
		}
		got := client.reviewCalls[0].req
		// The commit status carries the verdict; nothing withdraws a
		// REQUEST_CHANGES review.
		if got.Event != "COMMENT" {
			t.Fatalf("event = %q, want COMMENT", got.Event)
		}
		if kept, err := os.ReadFile(filepath.Join(dir, "pr-review.json")); err != nil || !bytes.Equal(kept, reviewBytes) {
			t.Fatalf("pr-review.json changed: %s (%v)", kept, err)
		}
		if got.Body != "Blocking security issue found." {
			t.Fatalf("body = %q, want blocking summary", got.Body)
		}
		if len(got.Comments) != 1 || got.Comments[0].Path != "pkg/auth.go" {
			t.Fatalf("comments = %+v, want 1 comment on pkg/auth.go", got.Comments)
		}
	})

	t.Run("empty_event_defaults_to_comment", func(t *testing.T) {
		dir := t.TempDir()
		writeValidArtifacts(t, dir, headSHA, baseSHA, 42, 500, 100)
		reviewBytes, err := json.Marshal(map[string]any{
			"schema":   "devcouncil.pr_review/v1",
			"head_sha": headSHA,
			"body":     "No event specified.",
			"comments": []any{},
		})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), reviewBytes, 0o644); err != nil {
			t.Fatal(err)
		}
		client := &fakePostClient{
			livePR: &PullRequestInfo{Number: 42, State: "open", HeadSHA: headSHA, BaseSHA: baseSHA, HeadRepoID: 500, BaseRepoID: 100},
		}
		if err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
		}); err != nil {
			t.Fatalf("ValidateAndPostArtifacts: %v", err)
		}
		if len(client.reviewCalls) != 1 || client.reviewCalls[0].req.Event != "COMMENT" {
			t.Fatalf("reviewCalls = %+v, want single COMMENT review", client.reviewCalls)
		}
	})
}

func TestValidateAndPostArtifactsPRReviewV1RejectsInvalidSchemaSHAAndEvent(t *testing.T) {
	headSHA := strings.Repeat("d", 40)
	baseSHA := strings.Repeat("e", 40)
	otherSHA := strings.Repeat("f", 40)

	cases := []struct {
		name    string
		payload map[string]any
	}{
		{
			name: "missing_schema_legacy_raw_cli_format",
			payload: map[string]any{
				"reviewed_head_sha": headSHA,
				"summary":           "Legacy unversioned payload",
			},
		},
		{
			name: "unknown_schema",
			payload: map[string]any{
				"schema":   "devcouncil.pr_review/v2",
				"head_sha": headSHA,
				"event":    "COMMENT",
				"body":     "Unknown schema version",
			},
		},
		{
			name: "missing_head_sha",
			payload: map[string]any{
				"schema": "devcouncil.pr_review/v1",
				"event":  "COMMENT",
				"body":   "Missing head_sha",
			},
		},
		{
			name: "non_hex_head_sha",
			payload: map[string]any{
				"schema":   "devcouncil.pr_review/v1",
				"head_sha": "not-a-40-hex-sha",
				"event":    "COMMENT",
				"body":     "Invalid head_sha",
			},
		},
		{
			name: "mismatched_head_sha",
			payload: map[string]any{
				"schema":   "devcouncil.pr_review/v1",
				"head_sha": otherSHA,
				"event":    "COMMENT",
				"body":     "Mismatched head_sha",
			},
		},
		{
			name: "approve_event_forbidden",
			payload: map[string]any{
				"schema":   "devcouncil.pr_review/v1",
				"head_sha": headSHA,
				"event":    "APPROVE",
				"body":     "Fork must never self-approve",
			},
		},
		{
			name: "unknown_event_forbidden",
			payload: map[string]any{
				"schema":   "devcouncil.pr_review/v1",
				"head_sha": headSHA,
				"event":    "DISMISS",
				"body":     "Unknown event",
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			writeValidArtifacts(t, dir, headSHA, baseSHA, 77, 500, 100)
			b, err := json.Marshal(tc.payload)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), b, 0o644); err != nil {
				t.Fatal(err)
			}
			client := &fakePostClient{
				livePR: &PullRequestInfo{Number: 77, State: "open", HeadSHA: headSHA, BaseSHA: baseSHA, HeadRepoID: 500, BaseRepoID: 100},
			}
			err = ValidateAndPostArtifacts(context.Background(), client, PostConfig{
				ArtifactsDir: dir, Owner: "octo", Repo: "repo", BaseRepoID: 100,
				WorkflowRunHeadSHA: headSHA, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
			})
			if err == nil {
				t.Fatalf("expected fail-closed error for %s, got nil", tc.name)
			}
			if len(client.commentCalls) != 0 {
				t.Fatalf("expected 0 sticky comment calls, got %+v", client.commentCalls)
			}
			if len(client.reviewCalls) != 0 {
				t.Fatalf("expected 0 review calls, got %+v", client.reviewCalls)
			}
			if len(client.statusCalls) != 1 || client.statusCalls[0].state != "error" || client.statusCalls[0].sha != headSHA {
				t.Fatalf("expected single fail-closed error status, got %+v", client.statusCalls)
			}
		})
	}
}

func TestParseManviReviewArtifactWithScope(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	baseSHA := strings.Repeat("b", 40)

	cases := []struct {
		name           string
		raw            string
		wantFullPR     bool
		wantFiles      []string
		wantIncomplete bool
	}{
		{
			name:           "full_complete_review",
			raw:            `{"schema":"` + ReviewSchemaVersion + `","head_sha":"` + headSHA + `","event":"COMMENT","files_reviewed":["a.go","b.go"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`,
			wantFullPR:     true,
			wantFiles:      []string{"a.go", "b.go"},
			wantIncomplete: false,
		},
		{
			name:           "incremental_complete_review",
			raw:            `{"schema":"` + ReviewSchemaVersion + `","head_sha":"` + headSHA + `","event":"COMMENT","incremental_from_sha":"` + baseSHA + `","files_reviewed":["a.go"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`,
			wantFullPR:     false,
			wantFiles:      []string{"a.go"},
			wantIncomplete: false,
		},
		{
			name:           "incomplete_review_files_omitted",
			raw:            `{"schema":"` + ReviewSchemaVersion + `","head_sha":"` + headSHA + `","event":"COMMENT","files_omitted":["big.go"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`,
			wantFullPR:     true,
			wantFiles:      nil,
			wantIncomplete: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, gotSHA, scope, err := ParseManviReviewArtifactWithScope([]byte(tc.raw), headSHA, nil)
			if err != nil {
				t.Fatalf("ParseManviReviewArtifactWithScope: %v", err)
			}
			if gotSHA != headSHA {
				t.Fatalf("headSHA = %q, want %q", gotSHA, headSHA)
			}
			if scope.FullPR != tc.wantFullPR {
				t.Fatalf("scope.FullPR = %v, want %v", scope.FullPR, tc.wantFullPR)
			}
			if strings.Join(scope.ReviewedFiles, ",") != strings.Join(tc.wantFiles, ",") {
				t.Fatalf("scope.ReviewedFiles = %v, want %v", scope.ReviewedFiles, tc.wantFiles)
			}
			if scope.Incomplete != tc.wantIncomplete {
				t.Fatalf("scope.Incomplete = %v, want %v", scope.Incomplete, tc.wantIncomplete)
			}
		})
	}
}
