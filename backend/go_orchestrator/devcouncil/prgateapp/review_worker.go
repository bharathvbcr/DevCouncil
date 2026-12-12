package prgateapp

import (
	"context"
	"crypto/ed25519"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
)

const (
	// DefaultBatchPollInterval controls how frequently the Go batch worker polls
	// in-flight AWS Bedrock batch jobs.
	DefaultBatchPollInterval = 10 * time.Second
)

// ReviewRouter abstracts *modelrouter.Coordinator for submitting/polling
// Bedrock batch jobs and running interactive Bedrock flex commands.
type ReviewRouter interface {
	SubmitBatch(ctx context.Context, req modelrouter.ReviewRequest) (modelrouter.BatchSubmission, error)
	CheckBatch(ctx context.Context, sub modelrouter.BatchSubmission) (modelrouter.BatchStatus, *modelrouter.ReviewOutcome, error)
	RunInteractive(ctx context.Context, req modelrouter.InteractiveRequest) (*modelrouter.ReviewOutcome, error)
}

type flexCommandJob struct {
	jobID          string
	deliveryID     string
	owner          string
	repoName       string
	pullNumber     int
	installationID int64
	repositoryID   int64
	ownerID        int64
	private        bool
	visibility     string
	baseSHA        string
	headSHA        string
	command        SlashCommand
	commentBody    string
	commentID      int64
}

func (s *Server) reviewEnabled() bool {
	return s.cfg.ReviewStore != nil && s.cfg.ReviewRouter != nil
}

func (s *Server) notifyBatch() {
	if s.batchNotify == nil {
		return
	}
	select {
	case s.batchNotify <- struct{}{}:
	default:
	}
}

// batchWorkerLoop recovers unfinished review jobs from the durable store on
// startup and advances queued/batch_submitted/rendering jobs asynchronously.
func (s *Server) batchWorkerLoop() {
	defer s.wg.Done()

	// Immediately recover any in-flight jobs persisted prior to restart.
	s.reconcileActiveBatchJobs()

	ticker := time.NewTicker(s.batchPollInterval)
	defer ticker.Stop()

	for {
		select {
		case <-s.batchStop:
			return
		case <-s.baseCtx.Done():
			return
		case <-s.batchNotify:
			s.reconcileActiveBatchJobs()
		case <-ticker.C:
			s.reconcileActiveBatchJobs()
		}
	}
}

func (s *Server) reconcileActiveBatchJobs() {
	if !s.reviewEnabled() {
		return
	}
	jobs, err := s.cfg.ReviewStore.ListActiveJobs()
	if err != nil {
		return
	}
	for _, job := range jobs {
		if s.baseCtx.Err() != nil {
			return
		}
		if job.Lane != dc.PRReviewLaneBatch {
			continue
		}
		s.advanceBatchJob(job)
	}
}

func (s *Server) advanceBatchJob(job ReviewJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	// Re-read current durable state to honor concurrent supersession.
	current, ok, err := s.cfg.ReviewStore.GetJob(job.ID)
	if err != nil || !ok || current.State.IsTerminal() {
		return
	}

	switch current.State {
	case JobStateQueued:
		s.submitQueuedBatchJob(ctx, current)
	case JobStateBatchSubmitted:
		s.pollSubmittedBatchJob(ctx, current)
	case JobStateRendering:
		s.recoverRenderingBatchJob(ctx, current)
	}
}

func (s *Server) submitQueuedBatchJob(ctx context.Context, job ReviewJob) {
	if job.Private && !s.checkReviewEntitlement(ctx, job) {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = "private repository entitlement denied"
			return nil
		})
		return
	}

	// Mint a fresh short-lived installation token; never persist it.
	token, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.InstallationID, job.Repo)
	if err != nil {
		return // transient failure; retry on next poll tick
	}

	// Post pending sticky status comment (scrubbed fail-closed).
	if statusMD, err := prreview.RenderStickyStatus(ctx, string(JobStateQueued), job.HeadSHA, "Queued for AWS Bedrock Batch multi-persona review.", s.cfg.Scrubber); err == nil {
		if commentResp, cErr := s.cfg.GitHub.UpsertStickyComment(ctx, token, job.Owner, job.Repo, job.PullNumber, prreview.StickyStatusMarker, statusMD); cErr == nil && commentResp != nil {
			_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
				j.StickyCommentID = commentResp.ID
				return nil
			})
		}
	}

	diff, err := s.cfg.GitHub.GetPullRequestDiff(ctx, token, job.Owner, job.Repo, job.PullNumber)
	if err != nil {
		return // transient failure; retry on next tick
	}

	// Check supersession again before paying for Bedrock submission.
	if s.isJobSuperseded(job.ID) {
		return
	}

	sub, err := s.cfg.ReviewRouter.SubmitBatch(ctx, modelrouter.ReviewRequest{
		JobID:      job.ID,
		Repository: job.Owner + "/" + job.Repo,
		PullNumber: job.PullNumber,
		BaseSHA:    job.BaseSHA,
		HeadSHA:    job.HeadSHA,
		Diff:       diff,
	})
	if err != nil {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("submit bedrock batch: %v", err)
			return nil
		})
		return
	}

	updated, err := s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
		j.State = JobStateBatchSubmitted
		j.BatchJobID = sub.BatchJobID
		j.ManifestURI = sub.ManifestURI
		j.OutputURI = sub.OutputURI
		j.ModelID = sub.ModelID
		j.Personas = sub.Personas
		return nil
	})
	if errors.Is(err, ErrJobSuperseded) {
		return
	}
	if err == nil {
		if statusMD, sErr := prreview.RenderStickyStatus(ctx, string(JobStateBatchSubmitted), updated.HeadSHA, fmt.Sprintf("Submitted to AWS Bedrock Batch (`%s`).", updated.BatchJobID), s.cfg.Scrubber); sErr == nil {
			_, _ = s.cfg.GitHub.UpsertStickyComment(ctx, token, updated.Owner, updated.Repo, updated.PullNumber, prreview.StickyStatusMarker, statusMD)
		}
	}
}

func (s *Server) pollSubmittedBatchJob(ctx context.Context, job ReviewJob) {
	sub := modelrouter.BatchSubmission{
		BatchJobID:  job.BatchJobID,
		ManifestURI: job.ManifestURI,
		OutputURI:   job.OutputURI,
		ModelID:     job.ModelID,
		Personas:    job.Personas,
	}
	status, outcome, err := s.cfg.ReviewRouter.CheckBatch(ctx, sub)
	if err != nil {
		return // transient poll error; retry on next tick
	}
	if status.State == modelrouter.BatchStateInProgress {
		return
	}
	if status.State != modelrouter.BatchStateCompleted || outcome == nil {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("bedrock batch ended with state %s: %s", status.State, status.Message)
			return nil
		})
		return
	}

	updated, err := s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
		j.State = JobStateRendering
		return nil
	})
	if err != nil {
		// Includes ErrJobSuperseded: stale review MUST NOT publish.
		return
	}
	s.renderAndPublishBatch(ctx, updated, outcome)
}

func (s *Server) recoverRenderingBatchJob(ctx context.Context, job ReviewJob) {
	sub := modelrouter.BatchSubmission{
		BatchJobID:  job.BatchJobID,
		ManifestURI: job.ManifestURI,
		OutputURI:   job.OutputURI,
		ModelID:     job.ModelID,
		Personas:    job.Personas,
	}
	status, outcome, err := s.cfg.ReviewRouter.CheckBatch(ctx, sub)
	if err != nil || status.State != modelrouter.BatchStateCompleted || outcome == nil {
		return
	}
	s.renderAndPublishBatch(ctx, job, outcome)
}

func (s *Server) renderAndPublishBatch(ctx context.Context, job ReviewJob, outcome *modelrouter.ReviewOutcome) {
	if s.isJobSuperseded(job.ID) {
		return
	}

	// Mint a FRESH short-lived GitHub installation token at publish time.
	token, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.InstallationID, job.Repo)
	if err != nil {
		return // retry on next tick
	}

	diff, err := s.cfg.GitHub.GetPullRequestDiff(ctx, token, job.Owner, job.Repo, job.PullNumber)
	if err != nil {
		return
	}

	rendered, err := prreview.RenderScrubbed(ctx, prreview.RenderInput{
		Repository: job.Owner + "/" + job.Repo,
		PullNumber: job.PullNumber,
		BaseSHA:    job.BaseSHA,
		HeadSHA:    job.HeadSHA,
		Diff:       diff,
		Outcome:    outcome,
	}, s.cfg.Scrubber)
	if err != nil {
		// Fail closed: never post unscrubbed review output.
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("egress scrubbing failed: %v", err)
			return nil
		})
		return
	}

	// Sign and persist dc.PRReviewRecord before publishing.
	keyID, privKey, err := s.reviewSigningKey()
	if err != nil {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("review signing key unavailable: %v", err)
			return nil
		})
		return
	}
	rec, err := prreview.BuildSignedPRReviewRecord(
		job.ID,
		job.Owner+"/"+job.Repo,
		job.PullNumber,
		job.BaseSHA,
		job.HeadSHA,
		outcome,
		keyID,
		privKey,
	)
	if err != nil {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("build signed pr review record: %v", err)
			return nil
		})
		return
	}
	if err := s.cfg.ReviewStore.SavePRReviewRecord(rec); err != nil {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
			j.State = JobStateFailed
			j.Error = fmt.Sprintf("persist pr review record: %v", err)
			return nil
		})
		return
	}

	// Final supersession check immediately before posting to GitHub.
	if s.isJobSuperseded(job.ID) {
		return
	}

	ghComments := toGitHubReviewComments(rendered.InlineComments)
	if _, err := s.cfg.GitHub.CreatePullRequestReview(ctx, token, job.Owner, job.Repo, job.PullNumber, PullRequestReviewRequest{
		CommitID: rendered.CommitID,
		Body:     rendered.Body,
		Event:    rendered.Event,
		Comments: ghComments,
	}); err != nil {
		return // transient GitHub failure; retry on next tick
	}

	if statusMD, sErr := prreview.RenderStickyStatus(ctx, string(JobStateCompleted), job.HeadSHA, fmt.Sprintf("Review published (%d inline comment(s), signed record `%s`).", len(ghComments), job.ID), s.cfg.Scrubber); sErr == nil {
		_, _ = s.cfg.GitHub.UpsertStickyComment(ctx, token, job.Owner, job.Repo, job.PullNumber, prreview.StickyStatusMarker, statusMD)
	}

	_, _ = s.cfg.ReviewStore.UpdateJob(job.ID, func(j *ReviewJob) error {
		j.State = JobStateCompleted
		j.ReviewRecordID = job.ID
		return nil
	})
}

func (s *Server) flexWorkerLoop() {
	defer s.wg.Done()
	for job := range s.flexJobs {
		s.processFlexJob(job)
		s.inFlight.Done()
	}
}

func (s *Server) processFlexJob(job flexCommandJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	if s.cfg.ReviewRouter == nil {
		return
	}

	if job.private && !s.checkReviewEntitlement(ctx, ReviewJob{
		InstallationID: job.installationID,
		RepositoryID:   job.repositoryID,
		Owner:          job.owner,
		Repo:           job.repoName,
		OwnerID:        job.ownerID,
		Visibility:     job.visibility,
		HeadSHA:        job.headSHA,
	}) {
		s.failFlexJob(job.jobID, "private repository entitlement denied")
		return
	}

	// Mint fresh short-lived installation token.
	token, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installationID, job.repoName)
	if err != nil {
		s.removeDelivery(job.deliveryID)
		s.failFlexJob(job.jobID, fmt.Sprintf("mint installation token: %v", err))
		return
	}

	baseSHA, headSHA := job.baseSHA, job.headSHA
	if baseSHA == "" || headSHA == "" {
		if pr, err := s.cfg.GitHub.GetPullRequest(ctx, token, job.owner, job.repoName, job.pullNumber); err == nil && pr != nil {
			baseSHA = pr.Base.SHA
			headSHA = pr.Head.SHA
		}
	}

	diff, err := s.cfg.GitHub.GetPullRequestDiff(ctx, token, job.owner, job.repoName, job.pullNumber)
	if err != nil {
		s.failFlexJob(job.jobID, fmt.Sprintf("fetch pr diff: %v", err))
		return
	}

	outcome, err := s.cfg.ReviewRouter.RunInteractive(ctx, modelrouter.InteractiveRequest{
		JobID:       job.jobID,
		Repository:  job.owner + "/" + job.repoName,
		PullNumber:  job.pullNumber,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		Command:     job.command.Name,
		Arguments:   job.command.Args,
		CommentBody: job.commentBody,
		Diff:        diff,
	})
	if err != nil {
		s.failFlexJob(job.jobID, fmt.Sprintf("flex inference failed: %v", err))
		return
	}

	// Sign and persist dc.PRReviewRecord when store and SHAs are present.
	if s.cfg.ReviewStore != nil && baseSHA != "" && headSHA != "" {
		keyID, privKey, err := s.reviewSigningKey()
		if err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("review signing key unavailable: %v", err))
			return
		}
		rec, err := prreview.BuildSignedPRReviewRecord(
			job.jobID,
			job.owner+"/"+job.repoName,
			job.pullNumber,
			baseSHA,
			headSHA,
			outcome,
			keyID,
			privKey,
		)
		if err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("build signed pr review record: %v", err))
			return
		}
		if err := s.cfg.ReviewStore.SavePRReviewRecord(rec); err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("persist pr review record: %v", err))
			return
		}
	}

	// Post either an inline PR review (/review, /improve with findings) or a
	// direct issue comment (/ask or summary-only reply), always fail-closed scrubbed.
	if (job.command.Name == "review" || job.command.Name == "improve") && len(outcome.Findings) > 0 {
		rendered, err := prreview.RenderScrubbed(ctx, prreview.RenderInput{
			Repository: job.owner + "/" + job.repoName,
			PullNumber: job.pullNumber,
			BaseSHA:    baseSHA,
			HeadSHA:    headSHA,
			Diff:       diff,
			Outcome:    outcome,
		}, s.cfg.Scrubber)
		if err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("egress scrubbing failed: %v", err))
			return
		}
		if _, err := s.cfg.GitHub.CreatePullRequestReview(ctx, token, job.owner, job.repoName, job.pullNumber, PullRequestReviewRequest{
			CommitID: rendered.CommitID,
			Body:     rendered.Body,
			Event:    rendered.Event,
			Comments: toGitHubReviewComments(rendered.InlineComments),
		}); err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("post flex pr review: %v", err))
			return
		}
	} else {
		replyText := strings.TrimSpace(outcome.Answer)
		if replyText == "" {
			replyText = strings.TrimSpace(outcome.Summary)
		}
		rawComment := fmt.Sprintf("### DevCouncil `/%s` (flex lane)\n\n%s", job.command.Name, replyText)
		scrubbed, err := s.cfg.Scrubber.Scrub(ctx, rawComment)
		if err != nil {
			// Fail closed: never publish unscrubbed output.
			s.failFlexJob(job.jobID, fmt.Sprintf("egress scrubbing failed: %v", err))
			return
		}
		if _, err := s.cfg.GitHub.CreateIssueComment(ctx, token, job.owner, job.repoName, job.pullNumber, scrubbed); err != nil {
			s.failFlexJob(job.jobID, fmt.Sprintf("post flex comment: %v", err))
			return
		}
	}

	if s.cfg.ReviewStore != nil && job.jobID != "" {
		_, _ = s.cfg.ReviewStore.UpdateJob(job.jobID, func(j *ReviewJob) error {
			j.State = JobStateRendering
			return nil
		})
		_, _ = s.cfg.ReviewStore.UpdateJob(job.jobID, func(j *ReviewJob) error {
			j.State = JobStateCompleted
			j.ReviewRecordID = job.jobID
			return nil
		})
	}
}

func (s *Server) failFlexJob(jobID, reason string) {
	if s.cfg.ReviewStore == nil || jobID == "" {
		return
	}
	_, _ = s.cfg.ReviewStore.UpdateJob(jobID, func(j *ReviewJob) error {
		j.State = JobStateFailed
		j.Error = reason
		return nil
	})
}

func (s *Server) isJobSuperseded(jobID string) bool {
	if s.cfg.ReviewStore == nil {
		return false
	}
	j, ok, err := s.cfg.ReviewStore.GetJob(jobID)
	return err == nil && ok && j.State == JobStateSuperseded
}

func (s *Server) checkReviewEntitlement(ctx context.Context, job ReviewJob) bool {
	if s.cfg.Entitlements == nil {
		return false
	}
	res, err := s.cfg.Entitlements.CheckPrivateRepo(ctx, EntitlementRequest{
		HeadSHA:              job.HeadSHA,
		InstallationID:       job.InstallationID,
		RepositoryID:         fmt.Sprintf("%d", job.RepositoryID),
		RepositoryName:       job.Owner + "/" + job.Repo,
		RepositoryOwnerID:    job.OwnerID,
		RepositoryVisibility: job.Visibility,
	})
	return err == nil && res.Allowed
}

func (s *Server) reviewSigningKey() (string, ed25519.PrivateKey, error) {
	if len(s.cfg.ReviewSignerKey) == ed25519.PrivateKeySize && strings.TrimSpace(s.cfg.ReviewSignerKeyID) != "" {
		return s.cfg.ReviewSignerKeyID, s.cfg.ReviewSignerKey, nil
	}
	return "", nil, errors.New("ed25519 review signing key is not configured")
}

func toGitHubReviewComments(in []prreview.InlineComment) []PullRequestReviewComment {
	if len(in) == 0 {
		return nil
	}
	out := make([]PullRequestReviewComment, 0, len(in))
	for _, c := range in {
		gc := PullRequestReviewComment{
			Path: c.Path,
			Line: c.Line,
			Side: c.Side,
			Body: c.Body,
		}
		if c.StartLine > 0 && c.StartLine < c.Line {
			gc.StartLine = c.StartLine
			gc.StartSide = c.Side
		}
		out = append(out, gc)
	}
	return out
}
