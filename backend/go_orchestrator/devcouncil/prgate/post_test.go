package prgate

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

type fakePostClient struct {
	livePR          *PullRequestInfo
	livePRErr       error
	statusCalls     []statusCall
	commentCalls    []commentCall
	createStatusErr error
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
	return f.createStatusErr
}

func (f *fakePostClient) UpsertStickyComment(_ context.Context, owner, repo string, prNumber int, body string) (int64, bool, error) {
	f.commentCalls = append(f.commentCalls, commentCall{owner, repo, prNumber, body})
	return 1, true, nil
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
