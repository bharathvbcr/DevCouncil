package main

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// prGateReviewTimeoutEnv bounds the agent review separately from --timeout,
	// which bounds DevMap. Like prGateProgressEnv it is not a flag, so that an
	// older devcouncil binary ignores it.
	prGateReviewTimeoutEnv     = "DEVCOUNCIL_PR_GATE_REVIEW_TIMEOUT"
	defaultPRGateReviewTimeout = 15 * time.Minute

	// manviTimeoutMargin is how much sooner Manvi is told to stop than it is
	// killed, so that it can say why and settle its budget.
	manviTimeoutMargin = 30 * time.Second

	// The pull request's own text is passed to Manvi as arguments. Manvi shows its
	// reviewers less than this, and an operating system refuses much more.
	maxManviTitleBytes       = 512
	maxManviDescriptionBytes = 8 << 10
	maxGitHubEventBytes      = 25 << 20

	// Asking Manvi which options it has must not hold up the review for long.
	manviHelpTimeout  = 5 * time.Second
	maxManviHelpBytes = 64 << 10

	// manviTriagePersona is the entry Manvi puts in its list of reviewers for the
	// triage model that can decide a change needs none. It is not a reviewer.
	manviTriagePersona = "lappi-pr-triage"

	manviProgressFileEnv      = "MANVI_REVIEW_PROGRESS_FILE"
	manviProgressSchema       = "manvi.review_progress/v1"
	maxManviProgressLineBytes = 512
	maxManviProgressBytes     = 64 << 10
)

// prGateReviewTimeout reads the agent review's timeout. Unlike the progress
// style a bad value is an error: it decides how long a paid review may run.
func prGateReviewTimeout() (time.Duration, error) {
	raw := strings.TrimSpace(os.Getenv(prGateReviewTimeoutEnv))
	if raw == "" {
		return defaultPRGateReviewTimeout, nil
	}
	timeout, err := time.ParseDuration(raw)
	if err != nil || timeout <= 0 {
		return 0, fmt.Errorf("review-timeout must be a positive duration such as 15m (got %.40q)", raw)
	}
	return timeout, nil
}

// manviReviewTimeout is the --timeout to give Manvi when it is killed at timeout.
func manviReviewTimeout(timeout time.Duration) time.Duration {
	return timeout - min(manviTimeoutMargin, timeout/2)
}

// manviOptions are the flags and environment variables that a Manvi binary says
// `manvi review` has. Nil has none.
type manviOptions map[string]bool

// probeManviOptions asks the binary for its help. The caller chooses which Manvi
// runs, and a release refuses to start on a flag or a MANVI_ variable that it does
// not know, so anything newer than the first release must be looked up here before
// it is used. env is the review's own environment, without any such variable. The
// probe runs in a new empty directory outside repoRoot.
func probeManviOptions(ctx context.Context, manviBin, repoRoot string, env []string, timeout time.Duration) (manviOptions, error) {
	dir, err := privateTempDir(repoRoot, "devcouncil-manvi-help-")
	if err != nil {
		return nil, err
	}
	defer func() { _ = os.RemoveAll(dir) }()
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, manviBin, "review", "--help") // #nosec G204 -- the same trusted binary as the review
	cmd.Dir = dir
	cmd.Env = append([]string(nil), env...)
	proc.EnforceSubprocessInvariants(cmd)
	stdout := &proc.CappedBuffer{Limit: maxManviHelpBytes}
	cmd.Stdout = stdout
	err, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	switch {
	case timedOut:
		return nil, errors.New("`manvi review --help` did not finish in time")
	case err != nil:
		return nil, fmt.Errorf("`manvi review --help`: %w", err)
	case stdout.Overflowed():
		return nil, fmt.Errorf("`manvi review --help` printed more than %d bytes", maxManviHelpBytes)
	}
	return parseManviOptions(stdout.String()), nil
}

// parseManviOptions takes the first word of each line, which is where the help
// lists its flags and variables. One that is only mentioned in another's
// description does not count: missing an option costs a detail, but using one that
// is not there costs the review.
func parseManviOptions(help string) manviOptions {
	options := manviOptions{}
	for line := range strings.Lines(help) {
		if words := strings.Fields(line); len(words) > 0 {
			options[words[0]] = true
		}
	}
	return options
}

// manviOptionalArgs are the arguments that a review can do without: when to stop,
// and which pull request this is. Those that this Manvi does not have, and values
// that are missing or not valid, are left out.
func manviOptionalArgs(opts manviReviewActionOptions, timeout time.Duration, has manviOptions) []string {
	var args []string
	add := func(name, value string) {
		if has[name] && value != "" {
			args = append(args, name, value)
		}
	}
	add("--timeout", manviReviewTimeout(timeout).String())
	if owner, repo, err := prgate.SplitRepository(opts.Repository); err == nil {
		add("--repo", owner+"/"+repo)
	}
	if opts.PRNumber > 0 {
		add("--pr", strconv.Itoa(opts.PRNumber))
	}
	add("--title", opts.Title)
	add("--description", opts.Description)
	return args
}

// privateTempDir makes a new directory that only this user can read, and returns
// its real path. It refuses one inside repoRoot, where the code under review could
// have put something in its way.
func privateTempDir(repoRoot, prefix string) (string, error) {
	made, err := os.MkdirTemp(os.Getenv("RUNNER_TEMP"), prefix)
	if err != nil {
		return "", err
	}
	dir, err := resolveRealPath(made)
	if err == nil {
		var root string
		if root, err = resolveRealPath(repoRoot); err == nil && isPathWithinRoot(root, dir) {
			err = errors.New("the temporary directory is inside the repository under review")
		}
	}
	if err != nil {
		_ = os.RemoveAll(made)
		return "", err
	}
	return dir, nil
}

// pullRequestTextFromEvent reads the title and description of pull request
// prNumber from the event that started the workflow. Both are written by the
// pull request's author: they go to Manvi, which treats them as untrusted and
// redacts them, and never into anything DevCouncil posts. They are empty if the
// event is unreadable or is about something else.
func pullRequestTextFromEvent(path string, prNumber int) (title, description string) {
	if strings.TrimSpace(path) == "" || prNumber <= 0 {
		return "", ""
	}
	raw, err := prgate.ReadRegularFileBounded(path, maxGitHubEventBytes)
	if err != nil {
		return "", ""
	}
	var event struct {
		PullRequest struct {
			Number int    `json:"number"`
			Title  string `json:"title"`
			Body   string `json:"body"`
		} `json:"pull_request"`
	}
	if json.Unmarshal(raw, &event) != nil || event.PullRequest.Number != prNumber {
		return "", ""
	}
	title = strings.Join(strings.Fields(event.PullRequest.Title), " ")
	return boundArgument(title, maxManviTitleBytes), boundArgument(event.PullRequest.Body, maxManviDescriptionBytes)
}

// boundArgument makes text safe to pass as one process argument: valid UTF-8 of
// at most limit bytes, with no control characters but line breaks and tabs. A NUL
// would stop the process from starting.
func boundArgument(s string, limit int) string {
	s = strings.Map(func(r rune) rune {
		if r != '\n' && r != '\t' && unicode.IsControl(r) {
			return -1
		}
		return r
	}, strings.ToValidUTF8(s, ""))
	if s = strings.TrimSpace(s); len(s) <= limit {
		return s
	}
	cut := limit
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return strings.TrimSpace(s[:cut])
}

// manviReviewSummary counts what a review found, for the report. The
// recommendation follows Manvi's exit code, which is what decides the commit
// status, so the two cannot disagree. raw is the scrubbed artifact. A part that is
// missing or has another shape counts as nothing.
func manviReviewSummary(raw []byte, manviExitCode int) prgate.AgentReviewSummary {
	var s prgate.AgentReviewSummary
	switch manviExitCode {
	case manviReviewExitOK:
		s.Recommendation = "no_concerns_found"
	case manviReviewExitChangesRequired:
		s.Recommendation = "changes_required"
	case manviReviewExitNeedsReview:
		s.Recommendation = "needs_review"
	}
	var fields map[string]json.RawMessage
	if json.Unmarshal(raw, &fields) != nil {
		return s
	}
	count := func(name string) int {
		var items []json.RawMessage
		_ = json.Unmarshal(fields[name], &items)
		return len(items)
	}
	s.FilesReviewed = count("files_reviewed")
	s.FilesOmitted = count("files_omitted") + count("files_skipped")
	s.Unanchored = count("unanchored_findings")
	number := func(name string) int {
		var n int
		_ = json.Unmarshal(fields[name], &n)
		return max(n, 0)
	}
	s.FindingsOverCap = number("findings_over_cap")
	s.ReviewersAtCap = number("reviewers_at_cap")
	s.Degraded = count("degraded") > 0 || s.FindingsOverCap > 0 || s.ReviewersAtCap > 0

	// The record holds every finding. The comments are only those that could be
	// placed on a line, and stand in for it where there is no record.
	type finding struct {
		Severity   string               `json:"severity"`
		Resolution dc.FindingResolution `json:"resolution"`
	}
	var record struct {
		Findings  []finding       `json:"findings"`
		Reviewers json.RawMessage `json:"reviewers"`
	}
	if json.Unmarshal(fields["review_record"], &record) != nil {
		record.Findings = nil
		_ = json.Unmarshal(fields["comments"], &record.Findings)
	}
	countManviReviewers(&s, record.Reviewers)
	for _, f := range record.Findings {
		if cmp.Or(f.Resolution, dc.ResolutionOpen) != dc.ResolutionOpen {
			continue
		}
		switch strings.ToLower(strings.TrimSpace(f.Severity)) {
		case "blocker", "critical":
			s.Blockers++
		case "major", "high", "error":
			s.Majors++
		case "nit", "low", "info":
			s.Nits++
		default:
			s.Minors++
		}
	}
	return s
}

// countManviReviewers adds who took part in the review to s. A reviewer counts as
// finished only if its entry says so in as many words. The files that no reviewer
// read do not count as reviewed: Manvi lists those it meant to show them.
func countManviReviewers(s *prgate.AgentReviewSummary, reviewers json.RawMessage) {
	var runs []json.RawMessage
	if json.Unmarshal(reviewers, &runs) != nil || len(runs) == 0 {
		return // does not say
	}
	for _, raw := range runs {
		var run struct {
			Persona string            `json:"persona"`
			Status  dc.ReviewerStatus `json:"status"`
		}
		finished := json.Unmarshal(raw, &run) == nil && run.Status == dc.ReviewerCompleted
		s.Degraded = s.Degraded || !finished
		if run.Persona == manviTriagePersona {
			continue
		}
		s.ReviewersTotal++
		if finished {
			s.ReviewersFinished++
		}
	}
	s.NoReviewers = s.ReviewersTotal == 0
	if s.ReviewersFinished == 0 {
		s.FilesReviewed, s.FilesOmitted = 0, s.FilesOmitted+s.FilesReviewed
	}
}

// manviProgressFile is the file Manvi appends its progress to while it reviews.
// Manvi shares its machine with the code under review, so what the file says is
// not trusted: only a known phase and small counts are taken from it, and those
// only move a progress display.
type manviProgressFile struct {
	dir  string
	path string
	file *os.File // read through one handle, so replacing the path changes nothing
	stop chan struct{}
	done sync.WaitGroup
}

// followManviProgress creates the file, in a new private directory outside
// repoRoot, and reports each valid line until close. pollEvery is how often it
// looks for more.
func followManviProgress(repoRoot string, pollEvery time.Duration, report func(prgate.AgentProgress)) (*manviProgressFile, error) {
	dir, err := privateTempDir(repoRoot, "devcouncil-manvi-progress-")
	if err != nil {
		return nil, err
	}
	p := &manviProgressFile{dir: dir, path: filepath.Join(dir, "progress.ndjson"), stop: make(chan struct{})}
	// O_EXCL: this is a new regular file, not something left at that path.
	if p.file, err = os.OpenFile(p.path, os.O_RDWR|os.O_CREATE|os.O_EXCL, 0o600); err != nil {
		_ = os.RemoveAll(dir)
		return nil, err
	}
	p.done.Go(func() {
		reader := manviProgressReader{report: report}
		tick := time.NewTicker(pollEvery)
		defer tick.Stop()
		for reader.readFrom(p.file) {
			select {
			case <-tick.C:
			case <-p.stop:
				return
			}
		}
	})
	return p, nil
}

// close stops the reading, waits for it, and removes the file.
func (p *manviProgressFile) close() {
	if p == nil {
		return
	}
	close(p.stop)
	p.done.Wait()
	_ = p.file.Close()
	_ = os.RemoveAll(p.dir)
}

// manviProgressReader turns the bytes of a growing progress file into reports.
type manviProgressReader struct {
	report  func(prgate.AgentProgress)
	total   int    // bytes read so far
	line    []byte // the last, unfinished line
	tooLong bool   // the unfinished line is over the limit and will be ignored
}

// readFrom takes in what r has now. It returns false once nothing more will be
// read, because of an error or the limit on the total.
func (m *manviProgressReader) readFrom(r io.Reader) bool {
	raw, err := io.ReadAll(io.LimitReader(r, int64(maxManviProgressBytes-m.total)))
	m.total += len(raw)
	for len(raw) > 0 {
		end := bytes.IndexByte(raw, '\n')
		part := raw
		if end >= 0 {
			part = raw[:end]
		}
		if m.tooLong = m.tooLong || len(m.line)+len(part) > maxManviProgressLineBytes; !m.tooLong {
			m.line = append(m.line, part...)
		}
		if end < 0 {
			break
		}
		if !m.tooLong {
			if p, ok := parseManviProgressLine(m.line); ok {
				m.report(p)
			}
		}
		m.line, m.tooLong = m.line[:0], false
		raw = raw[end+1:]
	}
	return err == nil && m.total < maxManviProgressBytes
}

// parseManviProgressLine reads one line, or returns false for anything that is not
// exactly a known schema, a known phase and counts in range.
func parseManviProgressLine(line []byte) (prgate.AgentProgress, bool) {
	var event struct {
		Schema         string            `json:"schema"`
		Phase          prgate.AgentPhase `json:"phase"`
		ReviewersDone  int               `json:"reviewers_done"`
		ReviewersTotal int               `json:"reviewers_total"`
		Findings       int               `json:"findings"`
	}
	if json.Unmarshal(line, &event) != nil || event.Schema != manviProgressSchema || event.Phase == "" {
		return prgate.AgentProgress{}, false
	}
	p := prgate.AgentProgress{
		Phase:          event.Phase,
		ReviewersDone:  event.ReviewersDone,
		ReviewersTotal: event.ReviewersTotal,
		FindingsSoFar:  event.Findings,
	}
	return p, p.Validate() == nil
}
