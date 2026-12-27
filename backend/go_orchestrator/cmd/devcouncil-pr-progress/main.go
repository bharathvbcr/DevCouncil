// Command devcouncil-pr-progress shows on a pull request that a PR Gate run has
// started, and cleans up after a run that ended without a result. It is used by
// .github/workflows/pr-gate-post.yml.
//
//	begin   post the working comment and a pending `devcouncil/pr-gate` status
//	settle  if the run left either behind, turn it into "did not finish"
//
// It is separate from `devcouncil` because that binary links the Gusset engine
// and needs a Rust release build first. This one builds with CGO_ENABLED=0 in
// seconds, so it can say something before the analysis has compiled its tools.
//
// It never reports a result: `devcouncil pr-gate post` does. What it writes is
// made only of constants, a checked commit SHA and a checked run URL, so it
// needs no dcredact.
//
// All input comes from the environment, and the token only from GITHUB_TOKEN.
package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	exitOK    = 0
	exitError = 1
	exitUsage = 2

	// Both stay inside the 5 minute limit of their jobs.
	beginTimeout  = 90 * time.Second
	settleTimeout = 3 * time.Minute

	settleAttempts = 3

	descIncomplete = "devcouncil pr-gate: the review did not finish; not a pass. Re-run it or push again"
	descSuperseded = "devcouncil pr-gate: superseded by a newer commit; not a pass"
	descClosed     = "devcouncil pr-gate: the pull request closed before its review; not a pass"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	os.Exit(run(ctx, os.Args[1:], os.Getenv, os.Stderr))
}

// job is one validated invocation.
type job struct {
	client  *prgate.GitHubClient
	owner   string
	repo    string
	headSHA string
	runID   string
	runURL  string
	getenv  func(string) string
	log     io.Writer
	sleep   func(context.Context, time.Duration) error
}

func run(ctx context.Context, args []string, getenv func(string) string, stderr io.Writer) int {
	if len(args) != 1 || (args[0] != "begin" && args[0] != "settle") {
		fmt.Fprintln(stderr, "usage: devcouncil-pr-progress begin|settle")
		return exitUsage
	}
	j, err := newJob(getenv, stderr)
	if err != nil {
		annotate(stderr, "error", err.Error())
		return exitUsage
	}
	if args[0] == "begin" {
		ctx, cancel := context.WithTimeout(ctx, beginTimeout)
		defer cancel()
		err = j.begin(ctx)
	} else {
		ctx, cancel := context.WithTimeout(ctx, settleTimeout)
		defer cancel()
		err = j.settle(ctx)
	}
	if err != nil {
		annotate(stderr, "error", err.Error())
		return exitError
	}
	return exitOK
}

func newJob(getenv func(string) string, stderr io.Writer) (*job, error) {
	owner, repo, err := prgate.SplitRepository(getenv("GITHUB_REPOSITORY"))
	if err != nil {
		return nil, err
	}
	token := strings.TrimSpace(getenv("GITHUB_TOKEN"))
	if token == "" {
		return nil, errors.New("GITHUB_TOKEN is not set")
	}
	headSHA := getenv("WR_HEAD_SHA")
	if !gitrev.IsSHA40(headSHA) {
		return nil, errors.New("WR_HEAD_SHA is not a 40-hex commit SHA")
	}
	// settle recognizes this run's own writes by the run ID and URL, so unlike
	// in a progress comment, neither is optional here.
	runID := getenv("GITHUB_RUN_ID")
	runURL := prgate.BuildRunURL(getenv("GITHUB_SERVER_URL"), getenv("GITHUB_REPOSITORY"), runID)
	if runURL == "" {
		return nil, errors.New("GITHUB_SERVER_URL and GITHUB_RUN_ID do not identify a workflow run")
	}
	return &job{
		client:  &prgate.GitHubClient{APIBase: getenv("GITHUB_API_URL"), Token: token},
		owner:   owner,
		repo:    repo,
		headSHA: headSHA,
		runID:   runID,
		runURL:  runURL,
		getenv:  getenv,
		log:     stderr,
		sleep:   sleepContext,
	}, nil
}

// oneTry returns a client that does not retry, for writing the comment. A wait
// between attempts would let the check made before the first go stale.
func (j *job) oneTry() *prgate.GitHubClient {
	c := *j.client
	c.DisableRetry = true
	return &c
}

func (j *job) progress(kind prgate.ProgressKind, style prgate.ProgressStyle) prgate.ProgressState {
	return prgate.ProgressState{HeadSHA: j.headSHA, Kind: kind, Style: style, RunURL: j.runURL, RunID: j.runID}
}

// begin marks the commit pending and posts the working comment. The two are
// independent: losing one must not cost the other.
func (j *job) begin(ctx context.Context) error {
	style, err := prgate.ParseProgressStyle(j.getenv("DEVCOUNCIL_PR_GATE_PROGRESS"))
	if err != nil {
		return err
	}
	headRepoID, err := parseID(j.getenv("WR_HEAD_REPO_ID"), "WR_HEAD_REPO_ID")
	if err != nil {
		return err
	}
	baseRepoID, err := parseID(j.getenv("GITHUB_REPO_ID"), "GITHUB_REPO_ID")
	if err != nil {
		return err
	}
	// The same checks the analysis makes, including that the live head is ours.
	pr, err := j.client.ResolvePullRequest(ctx, prgate.ResolvePRRequest{
		Owner:              j.owner,
		Repo:               j.repo,
		HeadSHA:            j.headSHA,
		HeadRepoID:         headRepoID,
		BaseRepoID:         baseRepoID,
		WorkflowRunPRsJSON: j.getenv("WR_PULL_REQUESTS_JSON"),
	})
	if errors.Is(err, prgate.ErrPullRequestClosed) {
		annotate(j.log, "notice", err.Error()+"; nothing to announce")
		return nil
	}
	if err != nil {
		return fmt.Errorf("resolve pull request: %w", err)
	}
	// Before the first write, so settle runs even if this process is killed
	// halfway through.
	if err := j.output("pr_number", strconv.Itoa(pr.Number)); err != nil {
		return err
	}

	// This one is retried: settle can only close a status that was opened.
	statusErr := j.client.CreatePendingStatus(ctx, j.owner, j.repo, j.headSHA, j.runURL)
	if statusErr == nil {
		statusErr = j.output("status_pending", "true")
	}

	var commentErr error
	if style != prgate.ProgressOff {
		commentErr = j.postWorkingComment(ctx, pr.Number, style)
	}
	return errors.Join(statusErr, commentErr)
}

func (j *job) postWorkingComment(ctx context.Context, prNumber int, style prgate.ProgressStyle) error {
	state := j.progress(prgate.ProgressWorking, style)
	// Nothing updates this comment between now and the result, so it names only
	// stages that stay true for the whole wait.
	state.Plan = []prgate.ProgressStage{prgate.StageEvaluate, prgate.StagePublish}
	state.Current = prgate.StageEvaluate
	body, err := prgate.RenderProgress(state)
	if err != nil {
		return err
	}
	client := j.oneTry()
	_, existing, found, err := client.FindStickyComment(ctx, j.owner, j.repo, prNumber)
	if err != nil {
		return err
	}
	// Two runs can review one commit, for example after the pull request is
	// reopened. If this job waited longer for a runner, the comment is not ours.
	if marker, ok := prgate.ParseProgressMarker(existing); found && ok && marker.HeadSHA == j.headSHA && laterRun(marker.RunID, j.runID) {
		annotate(j.log, "notice", "a later run is already reviewing this commit; its comment was left alone")
		return nil
	}
	_, _, err = client.UpsertStickyComment(ctx, j.owner, j.repo, prNumber, body)
	return err
}

// settle runs after a run that posted no result. It touches only what begin
// left behind: a status that is still this run's pending one, and a comment
// that still says this run is working.
func (j *job) settle(ctx context.Context) error {
	prNumber, err := strconv.Atoi(j.getenv("PR_NUMBER"))
	if err != nil || prNumber <= 0 {
		return errors.New("PR_NUMBER is not a pull request number")
	}
	return errors.Join(j.settleStatus(ctx, prNumber), j.settleComment(ctx, prNumber))
}

func (j *job) settleStatus(ctx context.Context, prNumber int) error {
	latest, found, err := j.client.LatestCommitStatus(ctx, j.owner, j.repo, j.headSHA)
	if err != nil {
		return err
	}
	if !found || latest.State != "pending" || latest.TargetURL != j.runURL {
		annotate(j.log, "notice", "the commit status is not this run's pending one; left alone")
		return nil
	}
	// An old commit must not stay pending for ever, but being replaced by a
	// newer push or outlived by its pull request is not a fault either, so say
	// which it was. If GitHub does not answer, "did not finish" is always true.
	desc := descIncomplete
	if pr, err := j.client.GetPullRequest(ctx, j.owner, j.repo, prNumber); err == nil {
		switch {
		case pr.HeadSHA != j.headSHA:
			desc = descSuperseded
		case pr.State == "closed":
			desc = descClosed
		}
	}
	if err := j.client.CreateCommitStatusWithTarget(ctx, j.owner, j.repo, j.headSHA, "error", desc, j.runURL); err != nil {
		return err
	}
	annotate(j.log, "notice", desc)
	return nil
}

// settleComment repeats the whole check on every attempt, not only the write: a
// newer run may take over the comment while this one waits.
func (j *job) settleComment(ctx context.Context, prNumber int) error {
	for attempt := 1; ; attempt++ {
		err := j.settleCommentOnce(ctx, prNumber)
		if err == nil || attempt >= settleAttempts {
			return err
		}
		if sleepErr := j.sleep(ctx, time.Duration(attempt)*2*time.Second); sleepErr != nil {
			return err
		}
	}
}

func (j *job) settleCommentOnce(ctx context.Context, prNumber int) error {
	client := j.oneTry()
	id, body, found, err := client.FindStickyComment(ctx, j.owner, j.repo, prNumber)
	if err != nil {
		return err
	}
	marker, ok := prgate.ParseProgressMarker(body)
	if !found || !ok || marker != (prgate.ProgressMarker{Kind: prgate.ProgressWorking, HeadSHA: j.headSHA, RunID: j.runID}) {
		annotate(j.log, "notice", "the comment does not say this run is working; left alone")
		return nil
	}
	live, err := j.headIsLive(ctx, client, prNumber)
	if err != nil {
		return err
	}
	if !live {
		annotate(j.log, "notice", "the pull request has a newer commit, whose run owns the comment; left alone")
		return nil
	}
	text, err := prgate.RenderProgress(j.progress(prgate.ProgressIncomplete, prgate.ProgressText))
	if err != nil {
		return err
	}
	err = client.EditComment(ctx, j.owner, j.repo, id, text)
	if errors.Is(err, prgate.ErrCommentNotFound) {
		return nil // Deleted meanwhile, so nothing is left saying "working".
	}
	return err
}

func (j *job) headIsLive(ctx context.Context, client *prgate.GitHubClient, prNumber int) (bool, error) {
	pr, err := client.GetPullRequest(ctx, j.owner, j.repo, prNumber)
	if err != nil {
		return false, err
	}
	return pr.HeadSHA == j.headSHA, nil
}

// output appends one value to GITHUB_OUTPUT. Callers pass only a number or a
// constant, so there is no newline to escape.
func (j *job) output(key, value string) error {
	path := j.getenv("GITHUB_OUTPUT")
	if path == "" {
		return nil
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return fmt.Errorf("write GITHUB_OUTPUT: %w", err)
	}
	_, err = fmt.Fprintf(f, "%s=%s\n", key, value)
	return errors.Join(err, f.Close())
}

func annotate(w io.Writer, level, msg string) {
	fmt.Fprintln(w, gitrev.Annotate(level, "DevCouncil PR Gate progress: "+msg))
}

func parseID(raw, name string) (int64, error) {
	id, err := strconv.ParseInt(raw, 10, 64)
	if err != nil || id <= 0 {
		return 0, fmt.Errorf("%s is not a positive ID", name)
	}
	return id, nil
}

// laterRun compares workflow run IDs, which GitHub hands out in rising order.
func laterRun(a, b string) bool {
	x, errX := strconv.ParseUint(a, 10, 64)
	y, errY := strconv.ParseUint(b, 10, 64)
	return errX == nil && errY == nil && x > y
}

func sleepContext(ctx context.Context, d time.Duration) error {
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}
