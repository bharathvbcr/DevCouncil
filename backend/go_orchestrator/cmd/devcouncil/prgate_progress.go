package main

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strconv"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// prGateProgressEnv selects live progress in the sticky comment: animated, text
// or off. It is an environment variable, not a flag, because action.yml can be
// newer than the devcouncil release it downloads, and an older binary ignores a
// variable it does not know but refuses a flag.
const prGateProgressEnv = "DEVCOUNCIL_PR_GATE_PROGRESS"

// prGateProgressLimits bounds what live progress may cost a run.
type prGateProgressLimits struct {
	minInterval  time.Duration // shortest gap between two progress writes
	writeTimeout time.Duration // one progress write, and the wait for the last one
	headCheck    time.Duration // the look at the live head before the result

	// A runner that cancels a job sends SIGINT and kills the process about ten
	// seconds later, so an early exit has less time than that.
	earlyExit      time.Duration // everything an early exit does
	earlyExitDrain time.Duration // the part of it spent on a write in flight

	pollEvery time.Duration // how often Manvi's progress file is read
}

// writeTimeout and headCheck together are the most that a hanging GitHub can add
// before the result is posted. They must stay under ten seconds.
var prGateProgressTiming = prGateProgressLimits{
	minInterval:    2 * time.Second,
	writeTimeout:   6 * time.Second,
	headCheck:      3 * time.Second,
	earlyExit:      5 * time.Second,
	earlyExitDrain: 2 * time.Second,
	pollEvery:      500 * time.Millisecond,
}

type prGateProgressOptions struct {
	Style            prgate.ProgressStyle
	AgentReview      bool
	APIBase          string
	GitHubRepository string
	BaseRepoID       string
	HeadRepoID       string
	PRNumber         string
	HeadSHA          string
}

// prGateProgress keeps the sticky comment current while the gate runs, then
// hands the same comment over to the result. All methods are safe on nil, which
// is what a run without progress uses.
//
// Nothing here may change the gate's outcome: errors are logged and dropped, and
// every wait is bounded.
type prGateProgress struct {
	ctx       context.Context // the run's; done once the run is cancelled
	client    *prgate.GitHubClient
	owner     string
	repo      string
	prNumber  int
	limits    prGateProgressLimits
	log       io.Writer
	reporter  *prgate.ProgressReporter
	finishing sync.Once

	mu         sync.Mutex
	state      prgate.ProgressState // Kind and Current as last asked for
	report     string               // finished static report, already scrubbed
	commentID  int64
	publishing bool // the run has begun to publish its result
	published  bool // the result is in the comment, or a newer commit owns it
	settled    bool // the whole run was published
}

// prGateProgressStyle reads the configured style. A typo in a display option must
// not fail the gate, so it only turns progress off.
func prGateProgressStyle() prgate.ProgressStyle {
	style, err := prgate.ParseProgressStyle(os.Getenv(prGateProgressEnv))
	if err != nil {
		fmt.Fprintln(os.Stdout, gitrev.Annotate("warning", "DevCouncil PR Gate: live progress is off: "+err.Error()))
	}
	return style
}

// prGateActionsRun returns the ID and the address of the workflow run this is.
// Either is empty if the environment does not give a valid one.
func prGateActionsRun(repository string) (id, runURL string) {
	n, err := parsePositiveInt64(os.Getenv("GITHUB_RUN_ID"))
	if err != nil {
		return "", ""
	}
	id = strconv.FormatInt(n, 10)
	return id, prgate.BuildRunURL(os.Getenv("GITHUB_SERVER_URL"), repository, id)
}

// startPRGateProgress begins live progress and returns at once. It returns nil,
// having sent nothing to GitHub, unless this is a same-repository pull request
// that the run may write to. The first write, like every other, first checks
// that the live head is still ours.
func startPRGateProgress(ctx context.Context, opts prGateProgressOptions) *prGateProgress {
	if opts.Style != prgate.ProgressAnimated && opts.Style != prgate.ProgressText {
		return nil
	}
	token := githubTokenFromEnv()
	baseRepoID, baseErr := parsePositiveInt64(opts.BaseRepoID)
	headRepoID, headErr := parsePositiveInt64(opts.HeadRepoID)
	prNumber, prErr := parsePositiveInt(opts.PRNumber)
	owner, repo, repoErr := prgate.SplitRepository(opts.GitHubRepository)
	if baseErr != nil || headErr != nil || prErr != nil || repoErr != nil ||
		baseRepoID != headRepoID || !gitrev.IsSHA40(opts.HeadSHA) || token == "" {
		return nil
	}

	plan := []prgate.ProgressStage{prgate.StagePrepare, prgate.StageRigor, prgate.StageMap, prgate.StageEvaluate}
	if opts.AgentReview {
		plan = append(plan, prgate.StageAgent)
	}
	plan = append(plan, prgate.StagePublish)
	runID, runURL := prGateActionsRun(opts.GitHubRepository)
	p := &prGateProgress{
		ctx: ctx,
		// One attempt each: a missed update is better than a late one.
		client:   &prgate.GitHubClient{APIBase: opts.APIBase, Token: token, DisableRetry: true},
		owner:    owner,
		repo:     repo,
		prNumber: prNumber,
		limits:   prGateProgressTiming,
		log:      os.Stderr,
		state: prgate.ProgressState{
			HeadSHA: opts.HeadSHA,
			Kind:    prgate.ProgressWorking,
			Style:   opts.Style,
			Plan:    plan,
			Current: prgate.StagePrepare,
			RunURL:  runURL,
			RunID:   runID,
		},
	}
	// Writes outlive a cancelled run: GitHub may still apply an edit that we gave
	// up on, and it would then land on top of the "did not finish" comment.
	p.reporter = prgate.NewProgressReporter(context.WithoutCancel(ctx), p.state, p.write, prgate.ReporterOptions{
		MinInterval:  p.limits.minInterval,
		WriteTimeout: p.limits.writeTimeout,
		OnError:      p.logError,
	})
	// A cancelled run may take a while to unwind, or be killed before it has, so
	// the comment is not left to the deferred finish alone.
	context.AfterFunc(ctx, p.interrupted)
	return p
}

func (p *prGateProgress) logError(err error) {
	fmt.Fprintf(p.log, "devcouncil pr-gate: progress comment not updated (the gate is not affected): %v\n", err)
}

// stage records that the run has reached a later stage. It never blocks.
func (p *prGateProgress) stage(s prgate.ProgressStage) {
	if p == nil {
		return
	}
	p.mu.Lock()
	p.state.Current = s
	p.mu.Unlock()
	p.reporter.Stage(s)
}

// agent records how far the agent review has got. It never blocks.
func (p *prGateProgress) agent(a prgate.AgentProgress) {
	if p != nil {
		p.reporter.Agent(a)
	}
}

// staticReport makes the finished static report, read from its scrubbed file,
// part of every later progress comment.
func (p *prGateProgress) staticReport(path string) {
	if p == nil {
		return
	}
	raw, err := prgate.ReadRegularFileBounded(path, prgate.MaxMarkdownArtifactBytes)
	if err != nil {
		return
	}
	p.mu.Lock()
	p.report = string(raw)
	p.mu.Unlock()
}

// write publishes one state. It is the reporter's sink, and the last write of a
// run that exits early.
func (p *prGateProgress) write(ctx context.Context, s prgate.ProgressState) error {
	p.mu.Lock()
	commentID, report := p.commentID, p.report
	p.mu.Unlock()

	if moved, err := p.headMoved(ctx); err != nil || moved {
		return err
	}
	commentID, taken, err := p.takenOver(ctx, commentID)
	if err != nil || taken {
		return err
	}
	body, err := prgate.ComposeInterim(s, report)
	if err != nil {
		return err
	}
	if commentID, err = p.put(ctx, p.client, commentID, body); err != nil {
		return err
	}
	p.mu.Lock()
	p.commentID = commentID
	p.mu.Unlock()
	return nil
}

// headMoved reports whether the pull request has a newer head, whose run then owns
// the comment. The answer is not kept: just after a push GitHub can still give the
// commit before ours, and that must not cost the result.
func (p *prGateProgress) headMoved(ctx context.Context) (bool, error) {
	live, err := p.client.GetPullRequest(ctx, p.owner, p.repo, p.prNumber)
	if err != nil {
		return false, err
	}
	if live.HeadSHA == p.state.HeadSHA {
		return false, nil
	}
	if !gitrev.IsSHA40(live.HeadSHA) {
		return false, errors.New("GitHub returned no head commit for the pull request")
	}
	return true, nil
}

// takenOver reports whether another run on the same commit owns the comment now:
// two events can start two runs. Only progress asks, never the result. It returns
// the comment's ID, or 0 if there is no comment yet.
func (p *prGateProgress) takenOver(ctx context.Context, commentID int64) (id int64, taken bool, err error) {
	var body string
	wrote := commentID > 0
	if wrote {
		body, err = p.client.CommentBody(ctx, p.owner, p.repo, commentID)
		if errors.Is(err, prgate.ErrCommentNotFound) {
			return commentID, false, nil // put posts a new one
		}
	} else {
		var found bool
		commentID, body, found, err = p.client.FindStickyComment(ctx, p.owner, p.repo, p.prNumber)
		if err == nil && !found {
			return 0, false, nil
		}
	}
	if err != nil {
		return 0, false, err
	}
	ours := cmp.Or(p.state.RunID, "0")
	if m, ok := prgate.ParseProgressMarker(body); ok {
		return commentID, m.HeadSHA == p.state.HeadSHA && laterRun(m.RunID, ours), nil
	}
	m, ok := prgate.ParseResultMarker(body)
	if ok && m.HeadSHA == p.state.HeadSHA && laterRun(m.RunID, ours) {
		return commentID, true, nil
	}
	// Any other result was there before this run began, and may be replaced. Once
	// this run has written, it can only be one that came in between.
	return commentID, wrote && m != (prgate.ResultMarker{HeadSHA: p.state.HeadSHA, RunID: ours}), nil
}

// laterRun compares workflow run IDs, which GitHub hands out in rising order.
func laterRun(a, b string) bool {
	x, errX := strconv.ParseUint(a, 10, 64)
	y, errY := strconv.ParseUint(b, 10, 64)
	return errX == nil && errY == nil && x > y
}

// put writes the sticky comment, editing the one this run already has. Going by
// its ID keeps a run to one comment even when the list does not show it yet, or
// when the token's login is not the one that comments are matched on.
func (p *prGateProgress) put(ctx context.Context, client *prgate.GitHubClient, commentID int64, body string) (int64, error) {
	if commentID > 0 {
		err := client.EditComment(ctx, p.owner, p.repo, commentID, body)
		if !errors.Is(err, prgate.ErrCommentNotFound) {
			return commentID, err
		}
	}
	commentID, _, err := client.UpsertStickyComment(ctx, p.owner, p.repo, p.prNumber, body)
	return commentID, err
}

// publishResult writes the final report over the progress comment, after the last
// progress write has ended. It writes nothing if a newer commit has been pushed:
// that commit's run owns the comment. If the live head cannot be read it writes,
// as a run without progress does.
func (p *prGateProgress) publishResult(ctx context.Context, client *prgate.GitHubClient, body string) error {
	p.mu.Lock()
	p.publishing = true
	p.state.Current = prgate.StagePublish
	p.mu.Unlock()
	// After setting publishing, so that a cancelled run is finished either here
	// or by interrupted, never by both at once.
	if err := ctx.Err(); err != nil {
		return err
	}
	p.reporter.Close(ctx)

	headCtx, cancel := context.WithTimeout(ctx, p.limits.headCheck)
	moved, err := p.headMoved(headCtx)
	cancel()
	if err != nil {
		p.logError(err)
	}
	p.mu.Lock()
	commentID := p.commentID
	p.mu.Unlock()
	if moved {
		fmt.Fprintln(os.Stdout, gitrev.Annotate("notice", "DevCouncil PR Gate: the pull request has a newer commit; leaving its comment alone. This commit still gets its status."))
	} else if commentID, err = p.put(ctx, client, commentID, body); err != nil {
		return err
	}
	p.mu.Lock()
	p.commentID, p.published = commentID, true
	p.mu.Unlock()
	return nil
}

// settle says that everything the run had to publish is published.
func (p *prGateProgress) settle() {
	if p == nil {
		return
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	p.settled = p.published
}

// interrupted runs when the run is cancelled. Once publishing has begun it leaves
// the comment to the deferred finish, so that the two do not overlap.
func (p *prGateProgress) interrupted() {
	p.mu.Lock()
	publishing := p.publishing
	p.mu.Unlock()
	if !publishing {
		p.finish()
	}
}

// finish must be deferred by the run. Unless the run settled, it replaces the
// comment with one saying that the review did not finish. That includes a result
// already in the comment when a later step failed: the commit status is then
// `error` or missing, and the comment must not still say it passed.
func (p *prGateProgress) finish() {
	if p == nil {
		return
	}
	p.finishing.Do(func() {
		ctx, cancel := context.WithTimeout(context.WithoutCancel(p.ctx), p.limits.earlyExit)
		defer cancel()
		drainCtx, stopDrain := context.WithTimeout(ctx, p.limits.earlyExitDrain)
		p.reporter.Close(drainCtx)
		stopDrain()

		p.mu.Lock()
		settled, state := p.settled, p.state
		p.mu.Unlock()
		if settled {
			return
		}
		state.Kind = prgate.ProgressIncomplete
		if err := p.write(ctx, state); err != nil {
			p.logError(err)
		}
	})
}

// agentReviewFailedSection stands where the agent review's counts would be when
// it gave none.
const agentReviewFailedSection = "#### Agent review\n\nThe agent review did not finish, so there is no result from it. This is not a pass."

// rewritePRGateMarkdown renders the report again after the agent review, which can
// change its outcome, so the comment and the Job Summary say what the commit
// status says. A gate that could not write its report has nothing to rewrite.
func rewritePRGateMarkdown(ctx context.Context, path string, rep prgate.Report, section string, scrubber *redact.Scrubber) error {
	if _, err := os.Stat(path); errors.Is(err, os.ErrNotExist) {
		return nil
	}
	md, err := prgate.InsertAgentReviewSection(prgate.RenderMarkdown(rep), section)
	if err != nil {
		return fmt.Errorf("render pr-gate.md: %w", err)
	}
	if md, err = prgate.ScrubMarkdown(ctx, md, scrubber); err != nil {
		return fmt.Errorf("scrub pr-gate.md: %w", err)
	}
	if err := writeFileAtomic(path, []byte(md)); err != nil {
		return fmt.Errorf("write pr-gate.md: %w", err)
	}
	return nil
}

// upsertPRGateResult posts the final report, through live progress when it is on,
// marked with the commit and run it is from.
func upsertPRGateResult(ctx context.Context, progress *prGateProgress, client *prgate.GitHubClient, owner, repo string, prNumber int, headSHA, body string) error {
	runID, _ := prGateActionsRun(owner + "/" + repo)
	body = prgate.AppendResultMarker(body, headSHA, runID)
	if progress != nil {
		return progress.publishResult(ctx, client, body)
	}
	_, _, err := client.UpsertStickyComment(ctx, owner, repo, prNumber, body)
	return err
}
