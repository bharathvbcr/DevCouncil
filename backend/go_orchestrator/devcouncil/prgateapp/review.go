package prgateapp

import (
	"context"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// ReviewRunner executes Stage 2 multi-persona reviews (and optional opt-in
// auto-fix commits) in-process after Stage 1 deterministic PR Gate checks
// complete on metered repositories.
type ReviewRunner interface {
	RunReview(ctx context.Context, req ReviewRequest) (ReviewResult, error)
}

// ReviewRequest carries the validated pull request metadata, deterministic
// Stage 1 report, and metered entitlement decision handed to a ReviewRunner.
type ReviewRequest struct {
	Owner           string
	Repo            string
	CloneURL        string
	InstallToken    string
	InstallationID  int64
	BaseSHA         string
	HeadSHA         string
	PreviousHeadSHA string
	HeadRef         string
	PullNumber      int
	Private         bool
	IsFork          bool
	Entitlement     EntitlementResult
	Stage1Report    prgate.Report
	GitHub          GitHubClient
	Scrubber        *redact.Scrubber
}

// ReviewResult holds the signed review record, inline review comments, and
// optional auto-fix commit produced by a Stage 2 ReviewRunner.
type ReviewResult struct {
	Record           *dc.ReviewRecord
	Summary          string
	Event            string // COMMENT | REQUEST_CHANGES (never APPROVE)
	Comments         []PullRequestReviewComment
	AutoFixCommitSHA string
	SettledNanoUSD   int64
	Skipped          bool
	SkipReason       string
}

// PullRequestReviewComment is one inline pull request review comment anchored
// to a repository file path and line number on the right side of the diff.
type PullRequestReviewComment struct {
	Path string `json:"path"`
	Line int    `json:"line"`
	Side string `json:"side,omitempty"` // RIGHT
	Body string `json:"body"`
}

// PullRequestReviewRequest is the payload sent to
// `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
// Event must be COMMENT or REQUEST_CHANGES; autonomous approval/merging is
// strictly prohibited.
type PullRequestReviewRequest struct {
	CommitID string                     `json:"commit_id,omitempty"`
	Body     string                     `json:"body"`
	Event    string                     `json:"event"` // COMMENT | REQUEST_CHANGES
	Comments []PullRequestReviewComment `json:"comments,omitempty"`
}

// PullRequestReviewResponse holds the GitHub Pull Request Review response fields.
type PullRequestReviewResponse struct {
	ID      int64  `json:"id"`
	HTMLURL string `json:"html_url,omitempty"`
	State   string `json:"state,omitempty"`
}

// BranchCommitFile describes one file change in an opt-in auto-fix commit.
type BranchCommitFile struct {
	Path    string `json:"path"`
	Content string `json:"content"`
	Mode    string `json:"mode,omitempty"` // defaults to "100644"
}

// BranchCommitRequest describes one verified, non-force-pushed auto-fix commit
// to be created on a non-fork pull request head branch.
type BranchCommitRequest struct {
	ParentSHA string             `json:"parent_sha"`
	Message   string             `json:"message"`
	Files     []BranchCommitFile `json:"files"`
}

// BranchCommitResponse holds the created commit SHA returned by GitHub.
type BranchCommitResponse struct {
	SHA     string `json:"sha"`
	HTMLURL string `json:"html_url,omitempty"`
}
