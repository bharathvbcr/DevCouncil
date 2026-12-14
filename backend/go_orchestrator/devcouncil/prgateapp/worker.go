package prgateapp

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	defaultWorkerPollInterval = 15 * time.Millisecond
)

// WorkerPoolConfig configures the pure-Go ReviewWorkerPool.
//
// Security boundary: ReviewWorkerPool NEVER holds a GitHub App RSA private key
// and NEVER mints `contents: write` tokens. It only requests short-lived
// `contents: read` tokens via Tokens (ReadOnlyTokenBroker) and hands verified
// outputs to Publisher (ReviewPublisher).
type WorkerPoolConfig struct {
	Store               JobStore
	Tokens              ReadOnlyTokenBroker
	Publisher           ReviewPublisher
	StaticEntitlements  EntitlementChecker
	AgenticEntitlements AgenticEntitlementChecker
	Runner              Runner
	Reviewer            AgenticReviewer
	BatchSubmitter      BatchReviewSubmitter
	FlexWorkers         int
	BatchWorkers        int
	JobTimeout          time.Duration
	LeaseTTL            time.Duration
	PollInterval        time.Duration
	WorkerIDPrefix      string
}

// ReviewWorkerPool claims durable jobs from JobStore, executes static
// `devcouncil pr-gate` and metered `manvi serve` (`work.review.pr` on flex lane
// or asynchronous Bedrock batch submission on batch lane), and hands signed
// outputs to the isolated Publisher.
type ReviewWorkerPool struct {
	cfg          WorkerPoolConfig
	jobTimeout   time.Duration
	leaseTTL     time.Duration
	pollInterval time.Duration
	idPrefix     string

	baseCtx context.Context
	cancel  context.CancelFunc
	wg      sync.WaitGroup

	mu      sync.Mutex
	stopped bool
	active  atomic.Int64
}

// NewReviewWorkerPool constructs and starts a ReviewWorkerPool with isolated
// flex-lane and batch-lane worker goroutines.
func NewReviewWorkerPool(cfg WorkerPoolConfig) *ReviewWorkerPool {
	flexWorkers := cfg.FlexWorkers
	if flexWorkers <= 0 {
		flexWorkers = DefaultWorkerCount
	}
	batchWorkers := cfg.BatchWorkers
	if batchWorkers <= 0 && cfg.BatchSubmitter != nil {
		batchWorkers = 1
	}
	jobTimeout := cfg.JobTimeout
	if jobTimeout <= 0 {
		jobTimeout = DefaultJobTimeout
	}
	leaseTTL := cfg.LeaseTTL
	if leaseTTL <= 0 {
		leaseTTL = DefaultLeaseTTL
	}
	pollInterval := cfg.PollInterval
	if pollInterval <= 0 {
		pollInterval = defaultWorkerPollInterval
	}
	idPrefix := strings.TrimSpace(cfg.WorkerIDPrefix)
	if idPrefix == "" {
		idPrefix = "review-worker"
	}

	baseCtx, cancel := context.WithCancel(context.Background())
	p := &ReviewWorkerPool{
		cfg:          cfg,
		jobTimeout:   jobTimeout,
		leaseTTL:     leaseTTL,
		pollInterval: pollInterval,
		idPrefix:     idPrefix,
		baseCtx:      baseCtx,
		cancel:       cancel,
	}

	for i := 0; i < flexWorkers; i++ {
		workerID := fmt.Sprintf("%s-flex-%d", idPrefix, i+1)
		p.wg.Add(1)
		go p.runLoop(workerID, []InferenceLane{LaneFlex})
	}
	for i := 0; i < batchWorkers; i++ {
		workerID := fmt.Sprintf("%s-batch-%d", idPrefix, i+1)
		p.wg.Add(1)
		go p.runLoop(workerID, []InferenceLane{LaneBatch})
	}
	return p
}

// WaitIdle blocks until the durable store has no queued or leased jobs and all
// workers are idle, or until ctx expires.
func (p *ReviewWorkerPool) WaitIdle(ctx context.Context) error {
	if p.cfg.Store == nil {
		return nil
	}
	ticker := time.NewTicker(10 * time.Millisecond)
	defer ticker.Stop()
	for {
		stats, err := p.cfg.Store.Stats(ctx)
		if err != nil {
			return err
		}
		batchQueued := stats.QueuedBatch
		if p.cfg.BatchWorkers <= 0 && p.cfg.BatchSubmitter == nil {
			batchQueued = 0
		}
		if stats.QueuedFlex == 0 && batchQueued == 0 && stats.Leased == 0 && p.active.Load() == 0 {
			return nil
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

// Shutdown stops claiming new jobs and waits for active workers to drain until
// ctx expires.
func (p *ReviewWorkerPool) Shutdown(ctx context.Context) error {
	p.mu.Lock()
	if !p.stopped {
		p.stopped = true
		p.cancel()
	}
	p.mu.Unlock()

	done := make(chan struct{})
	go func() {
		p.wg.Wait()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (p *ReviewWorkerPool) runLoop(workerID string, lanes []InferenceLane) {
	defer p.wg.Done()
	if p.cfg.Store == nil {
		return
	}

	var notifyCh <-chan struct{}
	if notifier, ok := p.cfg.Store.(interface{ Notify() <-chan struct{} }); ok {
		notifyCh = notifier.Notify()
	}

	for {
		if p.baseCtx.Err() != nil {
			return
		}
		job, ok, err := p.cfg.Store.ClaimJob(p.baseCtx, workerID, lanes, p.leaseTTL)
		if err != nil {
			if p.baseCtx.Err() != nil {
				return
			}
			p.waitPoll(notifyCh)
			continue
		}
		if !ok {
			p.waitPoll(notifyCh)
			continue
		}
		p.active.Add(1)
		p.processJob(workerID, job)
		p.active.Add(-1)
	}
}

func (p *ReviewWorkerPool) waitPoll(notifyCh <-chan struct{}) {
	timer := time.NewTimer(p.pollInterval)
	defer timer.Stop()
	if notifyCh != nil {
		select {
		case <-p.baseCtx.Done():
		case <-notifyCh:
		case <-timer.C:
		}
		return
	}
	select {
	case <-p.baseCtx.Done():
	case <-timer.C:
	}
}

func (p *ReviewWorkerPool) processJob(workerID string, job ReviewJob) {
	ctx, cancel := context.WithTimeout(p.baseCtx, p.jobTimeout)
	defer cancel()

	// Background lease renewal heartbeat so long reviews never lose their lease.
	renewDone := make(chan struct{})
	go func() {
		defer close(renewDone)
		interval := p.leaseTTL / 3
		if interval < 50*time.Millisecond {
			interval = 50 * time.Millisecond
		}
		ticker := time.NewTicker(interval)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				_ = p.cfg.Store.RenewLease(ctx, job.ID, workerID, p.leaseTTL)
			}
		}
	}()
	defer func() {
		cancel()
		<-renewDone
	}()

	if p.cfg.Publisher == nil || p.cfg.Tokens == nil {
		_ = p.cfg.Store.RemoveDelivery(context.Background(), job.DeliveryID)
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, "publisher or token broker unconfigured", false)
		return
	}

	// Load persisted per-PR state for incremental diffing and sticky comment ID.
	var (
		prState    PRReviewState
		hasPRState bool
	)
	if job.PRKey().Valid() {
		prState, hasPRState, _ = p.cfg.Store.GetPRState(ctx, job.PRKey())
	}

	// Resolve missing base/head SHAs (e.g. for `issue_comment` slash commands).
	if !gitrev.IsSHA40(job.BaseSHA) || !gitrev.IsSHA40(job.HeadSHA) {
		if info, err := p.cfg.Tokens.ResolvePullRequest(ctx, job.InstallationID, job.Owner, job.Repo, job.PullNumber); err == nil && info != nil {
			job.BaseSHA = info.BaseSHA
			job.HeadSHA = info.HeadSHA
			job.HeadRef = info.HeadRef
			job.IsFork = info.IsFork
		} else if hasPRState && gitrev.IsSHA40(prState.BaseSHA) && gitrev.IsSHA40(prState.ActiveHeadSHA) {
			job.BaseSHA = prState.BaseSHA
			job.HeadSHA = prState.ActiveHeadSHA
			job.HeadRef = prState.HeadRef
			job.IsFork = prState.IsFork
		} else {
			_ = p.cfg.Store.RemoveDelivery(context.Background(), job.DeliveryID)
			_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, "unable to resolve pull request commit SHAs", false)
			return
		}
	}

	// Handle asynchronous Bedrock batch-lane sweeps without blocking flex workers.
	if job.Lane == LaneBatch {
		p.processBatchJob(ctx, workerID, job)
		return
	}

	// Request a short-lived strictly read-only (`contents: read`) clone token
	// from the isolated publisher broker. Workers NEVER hold the RSA private key.
	readToken, err := p.cfg.Tokens.MintReadOnlyToken(ctx, job.InstallationID, job.Repo)
	if err != nil {
		_ = p.cfg.Store.RemoveDelivery(context.Background(), job.DeliveryID)
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, fmt.Sprintf("mint read-only token: %v", err), false)
		return
	}

	isCheckRunJob := job.Kind == JobKindPullRequest || job.Kind == JobKindMergeGroup

	// Post initial `in_progress` Check Run for pull_request and merge_group jobs.
	var checkRunID int64
	if isCheckRunJob {
		if id, initErr := p.cfg.Publisher.StartCheckRun(ctx, StartCheckRunRequest{
			InstallationID: job.InstallationID,
			Owner:          job.Owner,
			Repo:           job.Repo,
			HeadSHA:        job.HeadSHA,
		}); initErr == nil {
			checkRunID = id
		}
	}

	// Static entitlement gate (Requirement 5):
	//   - Public repositories ALWAYS run free and never consult the relay.
	//   - Private / internal repositories require server-side static entitlement
	//     from `gitpulse-relay` and fail closed on denial/error.
	if !job.IsPublicRepo() {
		if deniedCheck := p.checkPrivateStaticEntitlement(ctx, job); deniedCheck != nil {
			_, pubErr := p.cfg.Publisher.PublishReview(ctx, PublishRequest{
				InstallationID: job.InstallationID,
				Owner:          job.Owner,
				Repo:           job.Repo,
				PullNumber:     job.PullNumber,
				HeadSHA:        job.HeadSHA,
				CheckRunID:     checkRunID,
				CheckRun:       deniedCheck,
			})
			if pubErr != nil {
				_ = p.cfg.Store.RemoveDelivery(context.Background(), job.DeliveryID)
				_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, pubErr.Error(), false)
				return
			}
			_ = p.cfg.Store.CompleteJob(context.Background(), job.ID, workerID)
			return
		}
	}

	// Discover bounded open sibling PRs on the same base branch before running
	// the ephemeral checkout so CLIRunner can fetch overlapping sibling SHAs
	// before purging installation credentials.
	var (
		siblings       []SiblingPR
		inspectedCount int
		dedupDegraded  []string
	)
	if isCheckRunJob {
		if disc, ok := p.cfg.Tokens.(SiblingPRDiscoverer); ok {
			siblings, inspectedCount, dedupDegraded = disc.DiscoverSiblingPRs(ctx, DiscoverSiblingsRequest{
				InstallationID: job.InstallationID,
				Owner:          job.Owner,
				Repo:           job.Repo,
				BaseRef:        job.BaseRef,
				HeadSHA:        job.HeadSHA,
				PullNumber:     job.PullNumber,
			})
		}
	}

	// Authorize metered nano-USD budget envelope for agentic review strictly
	// separately from static `pr-gate` entitlement.
	var agenticBudget *PRReviewBudgetEnvelope
	var agenticDenyMsg string
	wantsAgentic := p.cfg.Reviewer != nil && (job.Kind == JobKindSlashCommand || p.cfg.AgenticEntitlements != nil)
	if wantsAgentic && p.cfg.AgenticEntitlements != nil {
		bRes, bErr := p.cfg.AgenticEntitlements.AuthorizeAgenticBudget(ctx, AgenticBudgetRequest{
			HeadSHA:              job.HeadSHA,
			InstallationID:       job.InstallationID,
			RepositoryID:         fmt.Sprintf("%d", job.RepositoryID),
			RepositoryName:       job.Owner + "/" + job.Repo,
			RepositoryOwnerID:    job.RepositoryOwnerID,
			RepositoryVisibility: job.NormalizedVisibility(),
			PullNumber:           job.PullNumber,
			Command:              string(job.Command),
			InferenceLane:        string(job.Lane),
		})
		if bErr == nil && bRes.Allowed && bRes.BudgetEnvelope.Valid() {
			env := bRes.BudgetEnvelope
			agenticBudget = &env
		} else if job.Kind == JobKindSlashCommand {
			code := sanitizeCode(bRes.ReasonCode)
			if code == "" {
				code = "budget_envelope_required"
			}
			agenticDenyMsg = fmt.Sprintf("DevCouncil agentic command `/%s` requires a positive metered nano-USD budget grant (`%s`). Static `pr-gate` checks remain unaffected.", job.Command, code)
		}
	} else if job.Kind == JobKindSlashCommand && p.cfg.AgenticEntitlements == nil {
		agenticDenyMsg = fmt.Sprintf("DevCouncil agentic command `/%s` requires metered budget authorization via GitPulse Relay; failing closed.", job.Command)
	}

	cloneURL := strings.TrimSpace(job.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.Owner, job.Repo)
	}

	runReq := RunRequest{
		Owner:             job.Owner,
		Repo:              job.Repo,
		CloneURL:          cloneURL,
		InstallToken:      readToken,
		BaseRef:           job.BaseRef,
		BaseSHA:           job.BaseSHA,
		HeadSHA:           job.HeadSHA,
		LastReviewedSHA:   prState.LastReviewedSHA,
		PullNumber:        job.PullNumber,
		EventType:         string(job.Kind),
		Private:           !job.IsPublicRepo(),
		Siblings:          siblings,
		InspectedSiblings: inspectedCount,
		DedupDegraded:     dedupDegraded,
	}

	var (
		staticReport  *prgate.Report
		staticCheck   *CheckRunRequest
		verifyReport  *VerifyReport
		verifyCheck   *CheckRunRequest
		dedupReport   *DedupReport
		dedupCheck    *CheckRunRequest
		agenticResult *PRReviewResult
		agenticErr    error
	)

	invokeAgentic := func(checkoutPath string, report *prgate.Report) {
		if p.cfg.Reviewer == nil || agenticBudget == nil {
			return
		}
		params := buildManviReviewParams(job, checkoutPath, prState.LastReviewedSHA, *agenticBudget, report)
		res, err := p.cfg.Reviewer.ReviewPR(ctx, params)
		if err != nil {
			agenticErr = err
			return
		}
		agenticResult = &res
	}

	buildFallbackDedup := func() *DedupReport {
		fb := DedupReport{
			BaseRef:           job.BaseRef,
			BaseSHA:           job.BaseSHA,
			HeadSHA:           job.HeadSHA,
			InspectedSiblings: inspectedCount,
			Degraded:          dedupDegraded,
		}
		for _, sib := range siblings {
			if len(sib.OverlappingPaths) > 0 {
				fb.Overlaps = append(fb.Overlaps, SiblingOverlap{
					Number:           sib.Number,
					HeadSHA:          sib.HeadSHA,
					OverlappingPaths: sib.OverlappingPaths,
				})
			}
		}
		return &fb
	}

	if p.cfg.Runner == nil {
		if isCheckRunJob {
			cr := buildDegradedCheckRun(job.HeadSHA, "DevCouncil PR Gate runner is not configured")
			staticCheck = &cr
			vc := buildDegradedVerifyCheckRun(job.HeadSHA, "DevCouncil Manvi verification runner is not configured")
			verifyCheck = &vc
			dc := buildDegradedDedupCheckRun(job.HeadSHA, "DevCouncil PR Dedup runner is not configured")
			dedupCheck = &dc
		}
		invokeAgentic("", nil)
	} else if scRunner, ok := p.cfg.Runner.(SuiteCheckoutRunner); ok {
		suite, runErr := scRunner.RunSuiteWithCheckout(ctx, runReq, func(_ context.Context, repoDir string, report prgate.Report) error {
			invokeAgentic(repoDir, &report)
			return nil
		})
		if runErr != nil {
			if isCheckRunJob {
				cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				staticCheck = &cr
				vc := buildDegradedVerifyCheckRun(job.HeadSHA, "Manvi verification failed to complete cleanly; failing closed")
				verifyCheck = &vc
				dc := buildDegradedDedupCheckRun(job.HeadSHA, "PR Dedup evaluation failed to complete cleanly; failing closed")
				dedupCheck = &dc
			}
		} else {
			if suite.PRGateErr != nil {
				if isCheckRunJob {
					cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
					staticCheck = &cr
				}
			} else {
				rep := suite.PRGate
				staticReport = &rep
			}
			if isCheckRunJob {
				vr := suite.Verify
				verifyReport = &vr
				dr := suite.Dedup
				dedupReport = &dr
			}
		}
	} else if suiteRunner, ok := p.cfg.Runner.(SuiteRunner); ok {
		suite, runErr := suiteRunner.RunSuite(ctx, runReq)
		if runErr != nil {
			if isCheckRunJob {
				cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				staticCheck = &cr
				vc := buildDegradedVerifyCheckRun(job.HeadSHA, "Manvi verification failed to complete cleanly; failing closed")
				verifyCheck = &vc
				dc := buildDegradedDedupCheckRun(job.HeadSHA, "PR Dedup evaluation failed to complete cleanly; failing closed")
				dedupCheck = &dc
			}
		} else {
			if suite.PRGateErr != nil {
				if isCheckRunJob {
					cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
					staticCheck = &cr
				}
			} else {
				rep := suite.PRGate
				staticReport = &rep
			}
			if isCheckRunJob {
				vr := suite.Verify
				verifyReport = &vr
				dr := suite.Dedup
				dedupReport = &dr
			}
		}
		invokeAgentic("", staticReport)
	} else if crRunner, ok := p.cfg.Runner.(CheckoutRunner); ok {
		rep, runErr := crRunner.RunWithCheckout(ctx, runReq, func(_ context.Context, repoDir string, report prgate.Report) error {
			invokeAgentic(repoDir, &report)
			return nil
		})
		if runErr != nil {
			if isCheckRunJob {
				cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				staticCheck = &cr
				vc := buildDegradedVerifyCheckRun(job.HeadSHA, "Manvi verification failed to complete cleanly; failing closed")
				verifyCheck = &vc
			}
		} else {
			staticReport = &rep
			if isCheckRunJob {
				vr := deriveVerifyReportFromPRGate(job.BaseSHA, job.HeadSHA, rep)
				verifyReport = &vr
			}
		}
		if isCheckRunJob {
			dedupReport = buildFallbackDedup()
		}
	} else {
		rep, runErr := p.cfg.Runner.Run(ctx, runReq)
		if runErr != nil {
			if isCheckRunJob {
				cr := buildDegradedCheckRun(job.HeadSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				staticCheck = &cr
				vc := buildDegradedVerifyCheckRun(job.HeadSHA, "Manvi verification failed to complete cleanly; failing closed")
				verifyCheck = &vc
			}
		} else {
			staticReport = &rep
			if isCheckRunJob {
				vr := deriveVerifyReportFromPRGate(job.BaseSHA, job.HeadSHA, rep)
				verifyReport = &vr
			}
		}
		if isCheckRunJob {
			dedupReport = buildFallbackDedup()
		}
		invokeAgentic("", staticReport)
	}

	// Build publish request.
	pubReq := PublishRequest{
		InstallationID:  job.InstallationID,
		Owner:           job.Owner,
		Repo:            job.Repo,
		PullNumber:      job.PullNumber,
		EventType:       string(job.Kind),
		BaseSHA:         job.BaseSHA,
		HeadSHA:         job.HeadSHA,
		HeadRef:         job.HeadRef,
		IsFork:          job.IsFork,
		CrossRepository: job.CrossRepository,
		CheckRunID:      checkRunID,
		StickyCommentID: prState.StickyCommentID,
		Command:         job.Command,
		CheckRun:        staticCheck,
		StaticReport:    staticReport,
		VerifyReport:    verifyReport,
		VerifyCheckRun:  verifyCheck,
		DedupReport:     dedupReport,
		DedupCheckRun:   dedupCheck,
		AgenticReview:   agenticResult,
		CommitAutoFix:   job.Command == SlashCommandAutoFix && !job.IsFork && agenticResult != nil && agenticResult.AutoFix != nil && agenticResult.AutoFix.Verified,
	}
	if agenticResult != nil {
		pubReq.StickyMarkdown = buildStickySummaryMarkdown(job, agenticResult)
	} else if agenticDenyMsg != "" {
		pubReq.StickyMarkdown = prgate.StickyMarker + "\n### DevCouncil PR Review\n\n" + agenticDenyMsg
	} else if agenticErr != nil && job.Kind == JobKindSlashCommand {
		pubReq.StickyMarkdown = fmt.Sprintf("%s\n### DevCouncil `/%s`\n\nAgentic review failed closed and could not complete.", prgate.StickyMarker, job.Command)
	}

	pubRes, pubErr := p.cfg.Publisher.PublishReview(ctx, pubReq)
	if pubErr != nil {
		_ = p.cfg.Store.RemoveDelivery(context.Background(), job.DeliveryID)
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, fmt.Sprintf("publish review: %v", pubErr), false)
		return
	}

	// Persist per-PR review state (`last_reviewed_sha`, `sticky_comment_id`, `active_head_sha`).
	if job.PRKey().Valid() {
		nextState := prState
		nextState.InstallationID = job.InstallationID
		nextState.Owner = job.Owner
		nextState.Repo = job.Repo
		nextState.PullNumber = job.PullNumber
		nextState.ActiveHeadSHA = job.HeadSHA
		nextState.BaseSHA = job.BaseSHA
		if job.HeadRef != "" {
			nextState.HeadRef = job.HeadRef
		}
		nextState.IsFork = job.IsFork
		if pubRes.StickyCommentID > 0 {
			nextState.StickyCommentID = pubRes.StickyCommentID
		}
		if agenticResult != nil {
			nextState.LastReviewedSHA = job.HeadSHA
		}
		_ = p.cfg.Store.UpsertPRState(context.Background(), nextState)
	}

	_ = p.cfg.Store.CompleteJob(context.Background(), job.ID, workerID)
}

func (p *ReviewWorkerPool) processBatchJob(ctx context.Context, workerID string, job ReviewJob) {
	if p.cfg.BatchSubmitter == nil {
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, "batch review submitter is not configured", false)
		return
	}
	if p.cfg.AgenticEntitlements == nil {
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, "agentic budget entitlement checker is not configured", false)
		return
	}
	bRes, err := p.cfg.AgenticEntitlements.AuthorizeAgenticBudget(ctx, AgenticBudgetRequest{
		HeadSHA:              job.HeadSHA,
		InstallationID:       job.InstallationID,
		RepositoryID:         fmt.Sprintf("%d", job.RepositoryID),
		RepositoryName:       job.Owner + "/" + job.Repo,
		RepositoryOwnerID:    job.RepositoryOwnerID,
		RepositoryVisibility: job.NormalizedVisibility(),
		PullNumber:           job.PullNumber,
		Command:              string(job.Command),
		InferenceLane:        string(LaneBatch),
	})
	if err != nil || !bRes.Allowed || !bRes.BudgetEnvelope.Valid() {
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, "agentic batch budget denied", false)
		return
	}
	if _, err := p.cfg.BatchSubmitter.SubmitBatchReview(ctx, BatchReviewSubmission{
		JobID:          job.ID,
		Repository:     job.Owner + "/" + job.Repo,
		PullNumber:     job.PullNumber,
		BaseSHA:        job.BaseSHA,
		HeadSHA:        job.HeadSHA,
		BudgetEnvelope: bRes.BudgetEnvelope,
		InferenceTier:  InferenceTierBatch,
	}); err != nil {
		_ = p.cfg.Store.FailJob(context.Background(), job.ID, workerID, fmt.Sprintf("submit batch review: %v", err), true)
		return
	}
	_ = p.cfg.Store.CompleteJob(context.Background(), job.ID, workerID)
}

func (p *ReviewWorkerPool) checkPrivateStaticEntitlement(ctx context.Context, job ReviewJob) *CheckRunRequest {
	headSHA := job.HeadSHA
	if p.cfg.StaticEntitlements == nil {
		req := CheckRunRequest{
			Name:       CheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Gate: private repository entitlement unconfigured",
				Summary: "Private repository verification requires server-side entitlement verification via GitPulse Relay. Entitlement checking is not configured on this app instance; failing closed.",
			},
		}
		return &req
	}

	entReq := EntitlementRequest{
		HeadSHA:              headSHA,
		InstallationID:       job.InstallationID,
		RepositoryID:         fmt.Sprintf("%d", job.RepositoryID),
		RepositoryName:       job.Owner + "/" + job.Repo,
		RepositoryOwnerID:    job.RepositoryOwnerID,
		RepositoryVisibility: job.NormalizedVisibility(),
	}
	res, err := p.cfg.StaticEntitlements.CheckPrivateRepo(ctx, entReq)
	if err == nil && res.Allowed {
		return nil
	}

	conclusion := "failure"
	title := "DevCouncil PR Gate: entitlement verification failed"
	summary := "Private repository entitlement verification could not be completed; failing closed."

	if err == nil && (res.QuotaLimited || res.TierRequired || res.ReasonCode == "pr_gate_quota_exceeded" || res.ReasonCode == "quota_exceeded" || res.ReasonCode == "feature_required" || res.ReasonCode == "account_not_found" || res.ReasonCode == "tier_required" || res.ReasonCode == "entitlement_denied") {
		conclusion = "action_required"
		if res.QuotaLimited || strings.Contains(res.ReasonCode, "quota") {
			title = "DevCouncil PR Gate: private repository quota exceeded"
			summary = "This private repository has exceeded its hosted DevCouncil PR Gate quota. Upgrade your GitPulse / DevCouncil subscription plan to resume private PR verification. Public repositories always run free."
		} else {
			title = "DevCouncil PR Gate: paid subscription required for private repositories"
			summary = "Hosted DevCouncil PR Gate requires an active Pro, Team, or Enterprise subscription for private and internal repositories. Public repositories always run 100% free."
		}
	}

	if code := sanitizeCode(res.ReasonCode); code != "" {
		summary += "\n\nReason code: `" + code + "`"
	}

	req := CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary,
		},
	}
	return &req
}

func buildManviReviewParams(job ReviewJob, checkoutPath, lastReviewedSHA string, budget PRReviewBudgetEnvelope, report *prgate.Report) PRReviewParams {
	taskID := fmt.Sprintf("pr-%d", job.PullNumber)
	if job.Command != "" {
		taskID = fmt.Sprintf("pr-%d-%s", job.PullNumber, job.Command)
	}
	params := PRReviewParams{
		CheckoutPath:    checkoutPath,
		BaseSHA:         job.BaseSHA,
		HeadSHA:         job.HeadSHA,
		LastReviewedSHA: lastReviewedSHA,
		Repository:      job.Owner + "/" + job.Repo,
		PullNumber:      job.PullNumber,
		TaskID:          taskID,
		BudgetEnvelope:  budget,
	}
	if report != nil && len(report.Blast.AffectedTests) > 0 {
		params.DevMapSlices = append(params.DevMapSlices, PRDevMapSlice{
			Path:          ".",
			AffectedTests: report.Blast.AffectedTests,
		})
	}
	if job.Command == SlashCommandAutoFix {
		params.AutoFix = &PRReviewAutoFixConfig{
			Enabled:  true,
			IsFork:   job.IsFork,
			MaxFiles: 3,
		}
	}
	return params
}

func buildStickySummaryMarkdown(job ReviewJob, res *PRReviewResult) string {
	var b strings.Builder
	b.WriteString(prgate.StickyMarker)
	b.WriteString("\n### DevCouncil PR Review")
	if job.Command != "" {
		fmt.Fprintf(&b, " (`/%s`)", job.Command)
	}
	b.WriteString("\n\n")
	if strings.TrimSpace(res.Summary) != "" {
		b.WriteString(strings.TrimSpace(res.Summary))
		b.WriteString("\n\n")
	}
	fmt.Fprintf(&b, "- **Reviewed Head SHA**: `%s`\n", res.ReviewedHeadSHA)
	if res.IncrementalFromSHA != "" {
		fmt.Fprintf(&b, "- **Incremental From SHA**: `%s`\n", res.IncrementalFromSHA)
	}
	fmt.Fprintf(&b, "- **Inference Tier**: `%s`\n", res.Budget.InferenceTier)
	if res.AutoFix != nil && res.AutoFix.Requested {
		if res.AutoFix.Verified && !job.IsFork {
			b.WriteString("- **Auto-Fix**: verified patch prepared\n")
		} else if res.AutoFix.SkippedReason != "" {
			fmt.Fprintf(&b, "- **Auto-Fix**: skipped (%s)\n", res.AutoFix.SkippedReason)
		}
	}
	return b.String()
}
