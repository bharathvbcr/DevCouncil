package prgateapp

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	maxReviewFindingsListed = 25
	// maxReviewSummaryBytes caps the reviewers' summary before sanitizing, which
	// can lengthen it about fourfold.
	maxReviewSummaryBytes = 10_000
	// maxReviewAnnotationBytes caps one finding in an annotation.
	maxReviewAnnotationBytes = 1000
	// inlineReviewTimeout bounds everything done to post inline comments, so the
	// check itself still gets completed when that is slow.
	inlineReviewTimeout = 25 * time.Second
)

// reviewRecordMatchesCommits reports whether a signed record is about exactly
// this change. A signature proves who reviewed; only these two digests, which
// the signature covers, say what. Without the check a record earned on one
// commit could be presented for another.
//
// Manvi derives them in serve/pr_review.go whenever the job names no criterion
// of its own, and the worker's jobs never do:
//
//	subject_hash     = "commit-sha256:" + hex(sha256(head))
//	criterion_sha256 = hex(sha256("pr-review:" + base + ".." + head))
func reviewRecordMatchesCommits(rec dc.ReviewRecord, baseSHA, headSHA string) bool {
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return false
	}
	subject := sha256.Sum256([]byte(headSHA))
	criterion := sha256.Sum256([]byte("pr-review:" + baseSHA + ".." + headSHA))
	return rec.SubjectHash == "commit-sha256:"+hex.EncodeToString(subject[:]) &&
		rec.CriterionSHA256 == hex.EncodeToString(criterion[:])
}

// parseFindingLocation splits a signed "path:line" location. It reports false
// for one with no line, which says which file but not where to put a comment.
func parseFindingLocation(location string) (path string, line int, ok bool) {
	location = strings.TrimSpace(location)
	at := strings.LastIndexByte(location, ':')
	if at <= 0 {
		return "", 0, false
	}
	line, err := strconv.Atoi(location[at+1:])
	if err != nil || line <= 0 || gitrev.CheckRepoPath(location[:at]) != nil {
		return "", 0, false
	}
	return location[:at], line, true
}

func findingSeverityRank(s dc.FindingSeverity) int {
	switch s {
	case dc.SeverityBlocker:
		return 0
	case dc.SeverityMajor:
		return 1
	default:
		return 2
	}
}

// sortedFindings returns the findings with the open ones first and, among
// those, the worst first, so that a limit cuts what matters least.
func sortedFindings(findings []dc.ReviewFinding) []dc.ReviewFinding {
	out := slices.Clone(findings)
	settled := func(f dc.ReviewFinding) int {
		if f.Resolution == dc.ResolutionOpen {
			return 0
		}
		return 1
	}
	slices.SortStableFunc(out, func(a, b dc.ReviewFinding) int {
		return cmp.Or(cmp.Compare(settled(a), settled(b)), cmp.Compare(findingSeverityRank(a.Severity), findingSeverityRank(b.Severity)))
	})
	return out
}

// placeableFindings returns the open findings that name a line, worst first,
// and how many open ones do not. The result carries the reviewers' own text.
func placeableFindings(rec dc.ReviewRecord) (placed []PRReviewComment, unplaced int) {
	for _, f := range sortedFindings(rec.Findings) {
		if f.Resolution != dc.ResolutionOpen {
			continue
		}
		path, line, ok := parseFindingLocation(f.Location)
		if !ok {
			unplaced++
			continue
		}
		placed = append(placed, PRReviewComment{
			Path: path, Line: line, Side: "RIGHT", Severity: string(f.Severity),
			Persona: f.Persona, Quote: f.Quote, Category: f.Category, Confidence: f.Confidence,
			Body: f.Summary, SuggestedPatch: f.SuggestedPatch,
		})
	}
	return placed, unplaced
}

// reviewCleaner makes text the reviewers wrote safe to publish in a check, which
// is only scrubbed as a whole after this: by then a redaction could bring a
// mention or an image back to life.
type reviewCleaner struct {
	ctx      context.Context
	scrubber *redact.Scrubber
	failed   bool // after one failure the rest is withheld without waiting for more
}

func (s *Server) newReviewCleaner(ctx context.Context) *reviewCleaner {
	return &reviewCleaner{ctx: ctx, scrubber: s.cfg.Scrubber}
}

func (c *reviewCleaner) scrub(text string) (string, error) {
	if c.failed {
		return "", errors.New("an earlier redaction failed")
	}
	clean, err := c.scrubber.Scrub(c.ctx, text)
	c.failed = err != nil
	return clean, err
}

// markdown cleans text and keeps about maxBytes of it. The cut comes after a
// first scrub, which must see whole tokens, and before sanitizing.
func (c *reviewCleaner) markdown(text string, maxBytes int) string {
	if strings.TrimSpace(text) == "" {
		return ""
	}
	text, err := prgate.UncoverReviewMarkdown(text, c.scrub)
	if err == nil {
		if len(text) > maxBytes {
			text = strings.ToValidUTF8(text[:maxBytes], "") + "…"
		}
		text, err = prgate.CleanReviewMarkdown(text, c.scrub)
	}
	if err != nil {
		return "(withheld: redaction failed)"
	}
	return text
}

// line is markdown for text that must stay on one line.
func (c *reviewCleaner) line(text string, maxBytes int) string {
	return c.markdown(strings.Join(strings.Fields(text), " "), maxBytes)
}

// finding is line for a finding's text, which must not come out empty. On one line,
// text that starts with a code fence is all fence and shows nothing. Its first
// readable line then stands in for it.
func (c *reviewCleaner) finding(text string, maxBytes int) string {
	if line := c.line(text, maxBytes); line != "" {
		return line
	}
	// The scrub must see all of the text: a line of a key on its own is no key.
	text, err := prgate.UncoverReviewMarkdown(text, c.scrub)
	if err != nil {
		return c.markdown(text, maxBytes)
	}
	for line := range strings.Lines(text) {
		if prgate.SanitizeReviewMarkdown(line) != "" {
			return c.line(line, maxBytes)
		}
	}
	return "(no text)"
}

// inlineReviewResult says what became of the findings that name a line.
type inlineReviewResult struct {
	posted      int
	alreadyOpen int
	omitted     int
	resolved    int
}

// reviewedHead is a head commit whose review passed, and the base branch it was
// reviewed against.
type reviewedHead struct{ sha, baseRef string }

// lastReviewedMemory tracks the last successfully reviewed head per pull request,
// and which review was started last. It keeps DefaultDeliveryMaxEntries.
type lastReviewedMemory struct {
	mu      sync.Mutex
	entries map[prKey]lastReviewedEntry
	order   []prKey
}

type lastReviewedEntry struct {
	head   reviewedHead
	newest string // reviewDispatchKey of the review that was started last
}

func newLastReviewedMemory() *lastReviewedMemory {
	return &lastReviewedMemory{entries: make(map[prKey]lastReviewedEntry)}
}

// begin notes that a review starts and returns the head it can start from.
func (m *lastReviewedMemory) begin(key prKey, review string) reviewedHead {
	m.mu.Lock()
	defer m.mu.Unlock()
	entry, exists := m.entries[key]
	if !exists {
		if len(m.order) >= DefaultDeliveryMaxEntries {
			delete(m.entries, m.order[0])
			m.order = m.order[1:]
		}
		m.order = append(m.order, key)
	}
	entry.newest = review
	m.entries[key] = entry
	return entry.head
}

// advance records the head of a clean review, unless a newer one has started
// since. The newer one did not start from this head, so it can still find a
// blocker in what this one passed, and the next review must not skip that.
func (m *lastReviewedMemory) advance(key prKey, review string, head reviewedHead) {
	if !gitrev.IsSHA40(head.sha) {
		return
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if entry, ok := m.entries[key]; ok && entry.newest == review {
		entry.head = head
		m.entries[key] = entry
	}
}

func (m *lastReviewedMemory) forget(key prKey) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if entry, ok := m.entries[key]; ok {
		entry.head = reviewedHead{}
		m.entries[key] = entry
	}
}

// inlineReviewMemory holds what became of the inline comments of each result, by
// reviewResultKey. It keeps the last DefaultDeliveryMaxEntries.
type inlineReviewMemory struct {
	mu      sync.Mutex
	results map[string]inlineReviewResult
	order   []string
}

func newInlineReviewMemory() *inlineReviewMemory {
	return &inlineReviewMemory{results: make(map[string]inlineReviewResult)}
}

// claim returns what is held for key, or holds meanwhile for it and returns
// false. The caller must then call record or release.
func (m *inlineReviewMemory) claim(key string, meanwhile inlineReviewResult) (inlineReviewResult, bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if held, ok := m.results[key]; ok {
		return held, true
	}
	if len(m.order) >= DefaultDeliveryMaxEntries {
		delete(m.results, m.order[0])
		m.order = m.order[1:]
	}
	m.results[key] = meanwhile
	m.order = append(m.order, key)
	return inlineReviewResult{}, false
}

func (m *inlineReviewMemory) record(key string, result inlineReviewResult) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.results[key]; ok {
		m.results[key] = result
	}
}

func (m *inlineReviewMemory) release(key string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	delete(m.results, key)
	m.order = slices.DeleteFunc(m.order, func(k string) bool { return k == key })
}

// reviewCheckKey identifies the check a callback completes.
func reviewCheckKey(payload ReviewCallbackPayload) string {
	return fmt.Sprintf("%d:%s/%s:%d", payload.InstallationID, strings.ToLower(payload.Owner), strings.ToLower(payload.Repo), payload.CheckRunID)
}

// reviewResultKey identifies one job's result for a check.
func reviewResultKey(payload ReviewCallbackPayload) string {
	return reviewCheckKey(payload) + ":" + payload.JobID
}

// recordingCommentLister remembers what it listed, to tell a finding that was
// already posted from one that could not be. It leaves out resolved threads.
type recordingCommentLister struct {
	list     OwnReviewCommentLister
	token    string
	existing []prgate.ExistingReviewComment
}

func (l *recordingCommentLister) ListPullRequestReviewComments(ctx context.Context, owner, repo string, prNumber int) ([]prgate.ExistingReviewComment, error) {
	existing, err := l.list.ListOwnReviewComments(ctx, l.token, owner, repo, prNumber)
	if err != nil {
		return existing, err
	}
	if mgr, ok := l.list.(OwnReviewThreadManager); ok && len(existing) > 0 {
		if threads, err := mgr.ListOwnReviewThreads(ctx, l.token, owner, repo, prNumber); err == nil {
			existing = prgate.WithoutResolved(existing, threads)
		}
	}
	l.existing = existing
	return existing, nil
}

type threadManagerAdapter struct {
	mgr   OwnReviewThreadManager
	token string
}

func (a threadManagerAdapter) ListPullRequestReviewThreads(ctx context.Context, owner, repo string, prNumber int) ([]prgate.ReviewThread, error) {
	return a.mgr.ListOwnReviewThreads(ctx, a.token, owner, repo, prNumber)
}

func (a threadManagerAdapter) ResolveReviewThread(ctx context.Context, threadID string) error {
	return a.mgr.ResolveReviewThread(ctx, a.token, threadID)
}

// resolveAddressedThreads resolves nothing unless scopeKnown says that the result
// covers what was asked for.
func (s *Server) resolveAddressedThreads(ctx context.Context, token string, payload ReviewCallbackPayload, scopeKnown bool, activeComments []PullRequestReviewComment) int {
	mgr, ok := s.cfg.GitHub.(OwnReviewThreadManager)
	if !ok || payload.PullNumber <= 0 {
		return 0
	}
	scope := prgate.ThreadReconciliationScope{
		FullPR:        strings.TrimSpace(payload.IncrementalFromSHA) == "",
		ReviewedFiles: payload.FilesReviewed,
		Incomplete:    !scopeKnown || !reviewIsWhole(payload),
	}
	// Findings that name no line are open too, though they have no comment.
	activeComments = slices.Clone(activeComments)
	for _, f := range payload.ReviewRecord.Findings {
		if _, _, ok := parseFindingLocation(f.Location); !ok && f.Resolution == dc.ResolutionOpen {
			activeComments = append(activeComments, PullRequestReviewComment{Path: prgate.FindingPath(f.Location)})
		}
	}
	adapter := threadManagerAdapter{mgr: mgr, token: token}
	resolved, err := prgate.ResolveAddressedThreads(ctx, adapter, adapter, payload.Owner, payload.Repo, payload.PullNumber, activeComments, scope)
	if err != nil {
		s.logger().Warn("failed to resolve some addressed review threads",
			"owner", payload.Owner, "repo", payload.Repo, "pull_number", payload.PullNumber, "resolved", resolved, "error", err)
	}
	return resolved
}

// postInlineReview posts the findings as comments on their lines and reconciles
// addressed bot review threads via GitHub GraphQL (including when len(placed)==0
// on a clean follow-up push). It returns false if inline reviews are turned off,
// the commit is not known to be the pull request's head, there were no placed
// findings to post, or GitHub refuses. The caller then shows placed findings as
// annotations instead.
func (s *Server) postInlineReview(ctx context.Context, token string, payload ReviewCallbackPayload, scopeKnown bool, placed []PRReviewComment) (inlineReviewResult, bool) {
	if !s.cfg.EnableInlineReviewComments || payload.PullNumber <= 0 {
		return inlineReviewResult{}, false
	}
	ctx, cancel := context.WithTimeout(ctx, inlineReviewTimeout)
	defer cancel()
	log := s.logger().With("owner", payload.Owner, "repo", payload.Repo, "pull_number", payload.PullNumber)

	head, err := s.pullRequestHeadSHA(ctx, token, payload.Owner, payload.Repo, payload.PullNumber)
	if err != nil {
		log.Warn("inline review not posted: could not confirm the head commit", "error", err)
		return inlineReviewResult{}, false
	}
	if head != payload.HeadSHA {
		return inlineReviewResult{}, false
	}

	// Clean follow-up push with zero placed findings: skip posting a noisy empty
	// review, but still reconcile addressed bot threads in the reviewed scope.
	if len(placed) == 0 {
		resolved := s.resolveAddressedThreads(ctx, token, payload, scopeKnown, nil)
		return inlineReviewResult{resolved: resolved}, false
	}

	// The relay delivers a result again if it missed the reply. Fingerprints
	// find the comments already posted, but a finding that quotes no code has
	// none, so the review itself is remembered too.
	key := reviewResultKey(payload)
	if earlier, repeat := s.inlineReviews.claim(key, inlineReviewResult{alreadyOpen: len(placed)}); repeat {
		// What was left out the first time still is, and has to be said again.
		return inlineReviewResult{alreadyOpen: earlier.posted + earlier.alreadyOpen, omitted: earlier.omitted, resolved: earlier.resolved}, true
	}
	posted := false
	defer func() {
		if !posted {
			s.inlineReviews.release(key)
		}
	}()

	sourceLine := s.headSourceLine(ctx, token, payload.Owner, payload.Repo, payload.HeadSHA)
	comments := make([]PullRequestReviewComment, 0, len(placed))
	for _, f := range placed {
		text, err := prgate.UncoverReviewMarkdown(f.Body, s.newReviewCleaner(ctx).scrub)
		if err != nil {
			log.Warn("inline review not posted: redaction failed", "error", err)
			return inlineReviewResult{}, false
		}
		patch, dropped, err := prgate.CleanSuggestedPatch(f.SuggestedPatch, s.newReviewCleaner(ctx).scrub)
		if err != nil {
			log.Warn("inline review not posted: suggested patch redaction failed", "error", err)
			return inlineReviewResult{}, false
		}
		if dropped != "" {
			path := f.Path
			if redact.ContainsFallbackSecret(path) {
				path = "(withheld)"
			}
			log.Warn("inline review suggested patch dropped", "path", path, "line", f.Line, "reason", dropped)
		}
		var srcLine string
		if patch != "" && sourceLine != nil {
			srcLine = sourceLine(f.Path, f.Line)
		}
		inlineFinding := prgate.InlineFinding{
			Path: f.Path, Line: f.Line, Side: f.Side, Severity: f.Severity, Persona: f.Persona,
			Category: f.Category, Confidence: f.Confidence, Quote: f.Quote, Body: text,
			SuggestedPatch: patch, SourceLine: srcLine,
		}
		comments = append(comments, PullRequestReviewComment{
			Path:              f.Path,
			Line:              f.Line,
			Side:              f.Side,
			Severity:          f.Severity,
			Body:              prgate.RenderInlineFinding(inlineFinding),
			Fingerprint:       prgate.FindingFingerprint(f.Path, f.Category, f.Quote),
			SuggestedPatch:    patch,
			SuggestionApplies: prgate.SuggestionApplies(inlineFinding),
		})
	}
	var (
		lister   prgate.ReviewCommentLister
		recorder *recordingCommentLister
	)
	if list, ok := s.cfg.GitHub.(OwnReviewCommentLister); ok {
		recorder = &recordingCommentLister{list: list, token: token}
		lister = recorder
	}
	review, ok, err := prgate.PreparePullRequestReview(ctx, lister, payload.Owner, payload.Repo, payload.PullNumber, PullRequestReviewRequest{
		CommitID: payload.HeadSHA,
		Body: fmt.Sprintf("### DevCouncil Manvi review of `%s`\n\nThe verdict and every finding are in the `%s` check.",
			payload.HeadSHA[:12], ManviReviewCheckRunName),
		Comments: comments,
	}, s.cfg.Scrubber)
	if err != nil {
		log.Warn("inline review not posted: scrubbing failed", "error", err)
		return inlineReviewResult{}, false
	}
	result := inlineReviewResult{posted: len(review.Comments)}
	if recorder != nil {
		_, result.alreadyOpen = prgate.SelectNewFindings(recorder.existing, comments)
	}
	result.omitted = len(comments) - result.posted - result.alreadyOpen
	if !ok || result.posted == 0 {
		// Nothing new to say. A review with no comments would only be noise.
		result.resolved = s.resolveAddressedThreads(ctx, token, payload, scopeKnown, comments)
		if posted = result.alreadyOpen > 0; posted {
			s.inlineReviews.record(key, result)
		}
		return result, posted
	}
	if _, err := s.cfg.GitHub.CreatePullRequestReview(ctx, token, payload.Owner, payload.Repo, payload.PullNumber, review); err != nil {
		log.Warn("inline review not posted, using annotations", "error", err)
		return inlineReviewResult{}, false
	}
	result.resolved = s.resolveAddressedThreads(ctx, token, payload, scopeKnown, comments)
	posted = true
	s.inlineReviews.record(key, result)
	return result, true
}

// pullRequestHeadSHA returns the pull request's head as GitHub has it now.
func (s *Server) pullRequestHeadSHA(ctx context.Context, token, owner, repo string, number int) (string, error) {
	reader, ok := s.cfg.GitHub.(PullRequestHeadReader)
	if !ok {
		return "", errGitHubCapabilityUnsupported
	}
	return reader.PullRequestHeadSHA(ctx, token, owner, repo, number)
}

// headSourceLine returns a per-callback lookup of 1-indexed lines in headSHA
// via PullRequestFileReader. Files are cached per callback and bounded by
// MaxPullRequestReviewComments; any lookup failure falls back to "".
func (s *Server) headSourceLine(ctx context.Context, token, owner, repo, headSHA string) func(path string, line int) string {
	reader, ok := s.cfg.GitHub.(PullRequestFileReader)
	if !ok || !gitrev.IsSHA40(headSHA) {
		return nil
	}
	files := make(map[string][]string)
	return func(path string, line int) string {
		if line < 1 || gitrev.CheckRepoPath(path) != nil {
			return ""
		}
		lines, seen := files[path]
		if !seen && len(files) < prgate.MaxPullRequestReviewComments {
			raw, err := reader.ReadPullRequestFile(ctx, token, owner, repo, headSHA, path)
			if err == nil {
				lines = strings.Split(string(raw), "\n")
			}
			files[path] = lines
		}
		if line > len(lines) {
			return ""
		}
		return lines[line-1]
	}
}
