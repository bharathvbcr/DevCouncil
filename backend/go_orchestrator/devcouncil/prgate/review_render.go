package prgate

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// MaxPullRequestReviewComments caps the inline comments in one review.
	MaxPullRequestReviewComments = 50

	// maxInlineFindingBytes caps one finding's text before sanitizing, which can
	// lengthen it about fourfold, so the comment stays under GitHub's 65,536.
	maxInlineFindingBytes = 12_000

	// maxInlineSuggestionBytes caps one finding's suggested_patch block.
	maxInlineSuggestionBytes = 4_000

	// maxFindingHeadlineBytes caps the line that names a finding in a list.
	maxFindingHeadlineBytes = 160
	maxFindingPathBytes     = 240

	// reviewCommentListTimeout bounds the lookup of earlier comments. It only
	// saves repeats, so it must not hold up the result for long.
	reviewCommentListTimeout = 30 * time.Second
)

// InlineFinding is one review finding to post on a changed line.
type InlineFinding struct {
	Path           string
	Line           int
	Side           string
	Severity       string
	Persona        string
	Category       string
	Confidence     string
	Quote          string // the code the finding is about; identifies it, not shown
	Body           string
	SuggestedPatch string
	SourceLine     string // the commented line in the head commit; "" if not known
}

var (
	// manviLabelRE is the "**[persona · severity]** " Manvi puts before a
	// finding's text.
	manviLabelRE = lazyRegexp(`^\*\*\[[^\[\]\n]*·[ \t]*([A-Za-z]+)[ \t]*\]\*\*[ \t]*`)
	reviewWordRE = lazyRegexp(`[^A-Za-z0-9 _,\-]+`)
)

func severityBadge(severity string) string {
	switch severityRank(severity) {
	case 0:
		return "🔴"
	case 1:
		return "🟠"
	case 2:
		return "🟡"
	default:
		return "⚪"
	}
}

// severityRank orders severities, worst first. An unknown word ranks above the
// ones known to be minor.
func severityRank(severity string) int {
	switch strings.ToLower(strings.TrimSpace(severity)) {
	case "blocker", "critical":
		return 0
	case "major", "high", "error":
		return 1
	case "minor", "medium", "warning":
		return 2
	case "nit", "low", "info":
		return 4
	default:
		return 3
	}
}

// reviewLabel reduces a short model-written label to plain words.
func reviewLabel(s string) string {
	s = strings.Join(strings.Fields(reviewWordRE().ReplaceAllString(s, " ")), " ")
	if len(s) > 80 { // ASCII only by now
		s = s[:80]
	}
	return SanitizeReviewMarkdown(strings.Trim(s, " _,-"))
}

// RenderInlineFinding renders the comment for one finding: severity, text, and a
// small footer. It uses no raw HTML, so sanitizing it again changes nothing. A
// finding with no text renders as "".
func RenderInlineFinding(f InlineFinding) string {
	body := strings.TrimSpace(f.Body)
	severity := reviewLabel(f.Severity)
	if m := manviLabelRE().FindStringSubmatch(body); m != nil && (strings.EqualFold(m[1], severity) || (severity != "" && severityRank(m[1]) == severityRank(severity) && severityRank(severity) != 3)) {
		body = body[len(m[0]):]
	}
	if len(body) > maxInlineFindingBytes {
		body = boundUTF8(body, maxInlineFindingBytes)
		body = SanitizeReviewMarkdown(body) + "\n\n_(truncated)_"
	} else {
		body = SanitizeReviewMarkdown(body)
	}
	if body == "" {
		return ""
	}
	if severity != "" {
		body = fmt.Sprintf("%s **%s**\n\n%s", severityBadge(severity), strings.ToUpper(severity[:1])+severity[1:], body)
	}
	if block := renderSuggestionBlock(f.SuggestedPatch, suggestionApplies(f)); block != "" {
		body += "\n\n" + block
	}
	var footer []string
	if persona := reviewLabel(f.Persona); persona != "" {
		footer = append(footer, "Reviewer: "+persona)
	}
	if category := reviewLabel(f.Category); category != "" {
		footer = append(footer, "Category: "+category)
	}
	switch confidence := strings.ToLower(strings.TrimSpace(f.Confidence)); confidence {
	case "high", "medium", "low":
		footer = append(footer, "Confidence: "+confidence)
	}
	if len(footer) > 0 {
		body += "\n\n_" + strings.Join(footer, " · ") + "_"
	}
	return body
}

// SuggestionApplies reports whether GitHub's "Commit suggestion" button would
// do what the finding means.
func SuggestionApplies(f InlineFinding) bool {
	return suggestionApplies(f)
}

// suggestionApplies reports whether GitHub's "Commit suggestion" button would do
// what the finding means. The button replaces the commented line, whole, with the
// block's text. That is only sure when the finding quotes all of that line, which
// takes the source to know, and the patch is one line that keeps its indentation.
// It is wrong for a removed line, and for a patch written as a diff.
func suggestionApplies(f InlineFinding) bool {
	patch, line := patchCode(f.SuggestedPatch), strings.TrimSpace(f.SourceLine)
	if line == "" || strings.TrimSpace(f.Quote) != line || strings.Contains(patch, "\n") ||
		strings.Contains(f.SourceLine, "\r") || // the block cannot say which line end to write
		strings.EqualFold(strings.TrimSpace(f.Side), "LEFT") {
		return false
	}
	if indentation(patch) != indentation(f.SourceLine) {
		return false
	}
	// Code can start with a sign too, as a YAML list item does, but then the
	// line it replaces does as well.
	if strings.HasPrefix(patch, "+") || strings.HasPrefix(patch, "-") {
		return patch[0] == line[0]
	}
	return !strings.HasPrefix(patch, "@@ ")
}

func indentation(line string) string {
	return line[:len(line)-len(strings.TrimLeft(line, " \t"))]
}

// renderSuggestionBlock formats a suggested patch that cleanSuggestedPatch let
// through, or returns "" if there is none to show. It is a GitHub ```suggestion
// fence if applies, and otherwise a plain one to read, which has no button.
func renderSuggestionBlock(raw string, applies bool) string {
	patch := patchCode(raw)
	if patch == "" || patchProblem(patch) != "" {
		return ""
	}
	// A fence breaks up "<!--", and committing that would change the code.
	if breakCommentOpeners(patch) != patch {
		return "Suggested change, to apply by hand (with no space in `<! --`):\n\n" + renderFence("", patch, true)
	}
	if applies {
		return renderFence("suggestion", patch, true)
	}
	return "Suggested change, to apply by hand:\n\n" + renderFence("", patch, true)
}

// FindingFingerprint identifies a finding across runs by file, category and the
// code it quotes, not by its wording, which changes, or its line, which moves.
// It returns "" when there is no quote, and when the quote was redacted: two
// different secrets on similar lines would then look like the same finding.
func FindingFingerprint(path, category, quote string) string {
	quote = strings.Join(strings.Fields(quote), " ")
	if quote == "" || containsReviewRedactionMarker(quote) || redact.ContainsFallbackSecret(quote) {
		return ""
	}
	category = strings.ToLower(strings.TrimSpace(category))
	sum := sha256.Sum256([]byte("devcouncil:finding v1\x00" + path + "\x00" + category + "\x00" + quote))
	return hex.EncodeToString(sum[:8])
}

var (
	fingerprintRE   = lazyRegexp(`^[0-9a-f]{16}$`)
	findingMarkerRE = lazyRegexp(`^<!-- devcouncil:finding v1 ([0-9a-f]{16}) -->$`)
)

// FindingMarker is the hidden line that carries a fingerprint in a posted
// comment, or "" if fp is not a fingerprint.
func FindingMarker(fp string) string {
	if !fingerprintRE().MatchString(fp) {
		return ""
	}
	return "<!-- devcouncil:finding v1 " + fp + " -->"
}

// ParseFindingMarkers returns the fingerprints on a comment's last lines, where
// we put them. One elsewhere in the body is quoted text.
func ParseFindingMarkers(body string) []string {
	lines := strings.Split(strings.TrimSpace(body), "\n")
	var fps []string
	for _, line := range slices.Backward(lines) {
		m := findingMarkerRE().FindStringSubmatch(strings.TrimSpace(line))
		if m == nil {
			break
		}
		fps = append(fps, m[1])
	}
	slices.Reverse(fps)
	return fps
}

// ExistingReviewComment is an inline comment our bot has already posted.
type ExistingReviewComment struct {
	ID     int64
	NodeID string // the same comment's ID in GraphQL
	Path   string
	Line   int // 0 when the line is no longer part of the diff
	Body   string
}

// ReviewCommentLister lists the inline comments our own bot has posted on a pull
// request, and no one else's.
type ReviewCommentLister interface {
	ListPullRequestReviewComments(ctx context.Context, owner, repo string, prNumber int) ([]ExistingReviewComment, error)
}

// ReviewThread is a GitHub pull request review thread with its root comment.
type ReviewThread struct {
	ID          string
	IsResolved  bool
	IsOutdated  bool
	Path        string
	BotAuthored bool
	AuthorLogin string
	RootBody    string
	RootNodeID  string // the root comment's GraphQL ID
	// HasReplies says that there is more than the root comment. The bot never
	// replies, so somebody else takes part.
	HasReplies bool
}

// ReviewThreadLister lists pull request review threads (typically via GraphQL).
type ReviewThreadLister interface {
	ListPullRequestReviewThreads(ctx context.Context, owner, repo string, prNumber int) ([]ReviewThread, error)
}

// ReviewThreadResolver resolves a pull request review thread by its GraphQL node ID.
type ReviewThreadResolver interface {
	ResolveReviewThread(ctx context.Context, threadID string) error
}

// ThreadReconciliationScope describes which files were evaluated by a review so
// thread reconciliation never closes open findings in skipped files.
type ThreadReconciliationScope struct {
	// FullPR is true when the review evaluated the entire pull request diff.
	FullPR bool
	// ReviewedFiles lists the repository-relative file paths that were read.
	// Threads in other files stay open. Only a full review may leave it nil,
	// which means that it does not say.
	ReviewedFiles []string
	// Incomplete is true when the review may have missed a finding that is still
	// open, or when it is not known what it covered. Nothing is resolved then.
	Incomplete bool
	// KeepFiles lists files with an open finding that has no fingerprint, so it
	// cannot be told apart from the threads there. Those threads stay open.
	KeepFiles []string
}

// BotLoginMatches reports whether a GraphQL comment author matches expectedBotLogin.
// In GitHub GraphQL, Bot actors have __typename=="Bot" and login without "[bot]".
// Human accounts (__typename=="User") never match.
func BotLoginMatches(authorType, authorLogin, expectedBotLogin string) bool {
	authorType = strings.TrimSpace(authorType)
	authorLogin = strings.TrimSpace(authorLogin)
	expectedBotLogin = strings.TrimSpace(expectedBotLogin)
	if authorLogin == "" || expectedBotLogin == "" {
		return false
	}
	if authorType != "" {
		if !strings.EqualFold(authorType, "Bot") {
			return false
		}
		gotSlug := strings.TrimSuffix(strings.ToLower(authorLogin), "[bot]")
		wantSlug := strings.TrimSuffix(strings.ToLower(expectedBotLogin), "[bot]")
		return gotSlug != "" && gotSlug == wantSlug
	}
	return strings.HasSuffix(strings.ToLower(expectedBotLogin), "[bot]") &&
		strings.EqualFold(authorLogin, expectedBotLogin)
}

// PlanResolvedThreads selects the GraphQL node IDs of unresolved, bot-authored
// threads carrying a valid `<!-- devcouncil:finding v1 ... -->` marker whose
// fingerprints are absent from activeFingerprints and whose file was reviewed. An
// incomplete review resolves nothing. Threads in scope.KeepFiles and those that
// somebody replied in stay open. An incremental review reads only the changed
// parts of a file, so there the thread's own lines must have changed too.
func PlanResolvedThreads(threads []ReviewThread, activeFingerprints map[string]bool, scope ThreadReconciliationScope) []string {
	if scope.Incomplete {
		return nil
	}
	var reviewedSet map[string]bool
	if !scope.FullPR || scope.ReviewedFiles != nil {
		reviewedSet = make(map[string]bool, len(scope.ReviewedFiles))
		for _, p := range scope.ReviewedFiles {
			if trimmed := strings.TrimSpace(p); trimmed != "" {
				reviewedSet[trimmed] = true
			}
		}
		if len(reviewedSet) == 0 {
			return nil
		}
	}

	seen := make(map[string]bool, len(threads))
	var toResolve []string
	for _, th := range threads {
		id := strings.TrimSpace(th.ID)
		if id == "" || seen[id] || th.IsResolved || !th.BotAuthored || th.HasReplies {
			continue
		}
		markers := ParseFindingMarkers(th.RootBody)
		if len(markers) == 0 {
			continue
		}
		if reviewedSet != nil && !reviewedSet[strings.TrimSpace(th.Path)] {
			continue
		}
		if !scope.FullPR && !th.IsOutdated {
			continue
		}
		if slices.Contains(scope.KeepFiles, strings.TrimSpace(th.Path)) {
			continue
		}
		stillActive := false
		for _, fp := range markers {
			if activeFingerprints[fp] {
				stillActive = true
				break
			}
		}
		if stillActive {
			continue
		}
		seen[id] = true
		toResolve = append(toResolve, id)
	}
	return toResolve
}

// ResolveAddressedThreads lists review threads on a pull request, selects
// addressed bot-authored fingerprinted threads within scope via
// PlanResolvedThreads, and resolves each via resolver. activeComments are all
// open findings, those without a line included. One without a fingerprint keeps
// every thread in its file open, and one that also names no file keeps them all.
// It stops at the first refusal of the token, which would refuse the rest as well.
func ResolveAddressedThreads(
	ctx context.Context,
	lister ReviewThreadLister,
	resolver ReviewThreadResolver,
	owner, repo string,
	prNumber int,
	activeComments []PullRequestReviewComment,
	scope ThreadReconciliationScope,
) (int, error) {
	if lister == nil || resolver == nil || prNumber <= 0 || scope.Incomplete {
		return 0, nil
	}
	active := make(map[string]bool, len(activeComments))
	keep := slices.Clone(scope.KeepFiles)
	for _, c := range activeComments {
		path := strings.TrimSpace(c.Path)
		switch {
		case c.Fingerprint != "":
			active[c.Fingerprint] = true
		case path == "":
			return 0, nil
		default:
			keep = append(keep, path)
		}
	}
	scope.KeepFiles = keep
	listCtx, cancel := context.WithTimeout(ctx, reviewCommentListTimeout)
	threads, err := lister.ListPullRequestReviewThreads(listCtx, owner, repo, prNumber)
	cancel()
	if err != nil {
		return 0, err
	}
	toResolve := PlanResolvedThreads(threads, active, scope)
	resolved := 0
	var errs []error
	for i, id := range toResolve {
		if err := resolver.ResolveReviewThread(ctx, id); err != nil {
			errs = append(errs, fmt.Errorf("resolve thread %s: %w", id, err))
			if errors.Is(err, ErrPermissionRefused) {
				errs = append(errs, fmt.Errorf("%d more thread(s) not tried", len(toResolve)-i-1))
				break
			}
			continue
		}
		resolved++
	}
	return resolved, errors.Join(errs...)
}

// postedSeverityRE is the first line RenderInlineFinding gives a comment.
var postedSeverityRE = lazyRegexp(`^\S+ \*\*([A-Za-z0-9 _,\-]+)\*\*$`)

// postedSeverity reads the severity off a comment RenderInlineFinding made, or
// returns "" if it shows none.
func postedSeverity(body string) string {
	first, _, _ := strings.Cut(strings.TrimSpace(body), "\n")
	if m := postedSeverityRE().FindStringSubmatch(strings.TrimSpace(first)); m != nil {
		return m[1]
	}
	return ""
}

// WithoutResolved drops the comments whose thread is resolved. A finding that
// comes back must be posted again: nobody sees it in a resolved thread.
func WithoutResolved(existing []ExistingReviewComment, threads []ReviewThread) []ExistingReviewComment {
	resolved := map[string]bool{}
	for _, th := range threads {
		if th.IsResolved && th.RootNodeID != "" {
			resolved[th.RootNodeID] = true
		}
	}
	return slices.DeleteFunc(slices.Clone(existing), func(c ExistingReviewComment) bool { return resolved[c.NodeID] })
}

// SelectNewFindings drops the comments that are already on the pull request and
// returns the rest with the number dropped. existing must hold only our bot's
// comments. A comment is dropped only against an earlier one with the same
// fingerprint whose line is still current and whose severity is at least as bad:
// a fingerprint does not cover what is said, so a nit must not hide a blocker
// about the same code. Each earlier comment accounts for one finding: the same
// mistake made twice needs two comments.
func SelectNewFindings(existing []ExistingReviewComment, comments []PullRequestReviewComment) ([]PullRequestReviewComment, int) {
	fresh, repeated := splitRepeatedFindings(existing, comments)
	return fresh, len(repeated)
}

func splitRepeatedFindings(existing []ExistingReviewComment, comments []PullRequestReviewComment) (fresh, repeated []PullRequestReviewComment) {
	type openComment struct{ line, rank int }
	posted := map[string][]openComment{} // by fingerprint
	for _, e := range existing {
		if e.Line <= 0 {
			continue
		}
		for _, fp := range ParseFindingMarkers(e.Body) {
			posted[fp] = append(posted[fp], openComment{e.Line, severityRank(postedSeverity(e.Body))})
		}
	}
	isRepeat := make([]bool, len(comments))
	// Same line first, so that of two copies the one left over is the new one.
	for _, sameLine := range []bool{true, false} {
		for i, c := range comments {
			if isRepeat[i] || c.Fingerprint == "" {
				continue
			}
			at := slices.IndexFunc(posted[c.Fingerprint], func(o openComment) bool {
				return o.rank <= severityRank(c.Severity) && (!sameLine || o.line == c.Line)
			})
			if at < 0 {
				continue
			}
			posted[c.Fingerprint] = slices.Delete(posted[c.Fingerprint], at, at+1)
			isRepeat[i] = true
		}
	}
	for i, c := range comments {
		if isRepeat[i] {
			repeated = append(repeated, c)
		} else {
			fresh = append(fresh, c)
		}
	}
	return fresh, repeated
}

// listFindings renders heading and under it the findings that get no comment of
// their own, worst first and at most MaxPullRequestReviewComments. The result is
// not sanitized yet.
func listFindings(ctx context.Context, heading string, findings []PullRequestReviewComment, scrubber *redact.Scrubber) (string, error) {
	findings = slices.Clone(findings)
	slices.SortStableFunc(findings, func(a, b PullRequestReviewComment) int {
		return cmp.Compare(severityRank(a.Severity), severityRank(b.Severity))
	})
	var b strings.Builder
	fmt.Fprintf(&b, "_%d finding(s) %s._\n\n", len(findings), heading)
	for i, c := range findings {
		if i == MaxPullRequestReviewComments {
			fmt.Fprintf(&b, "- and %d more\n", len(findings)-i)
			break
		}
		// Before the headline is cut, which could leave half a token.
		text, err := CleanReviewMarkdown(c.Body, func(text string) (string, error) { return scrubber.Scrub(ctx, text) })
		if err != nil {
			return "", fmt.Errorf("scrub listed finding: %w", err)
		}
		at := ""
		if c.Path != "" {
			at = boundUTF8(strings.ReplaceAll(c.Path, "`", "'"), maxFindingPathBytes)
			if c.Line > 0 {
				at += fmt.Sprintf(":%d", c.Line)
			}
			at = " `" + at + "`"
		}
		fmt.Fprintf(&b, "- %s%s: %s\n", cmp.Or(reviewLabel(c.Severity), "finding"), at, findingHeadline(text))
	}
	return b.String() + "\n", nil
}

// findingHeadline is the start of the first line of text in a comment that
// RenderInlineFinding made.
func findingHeadline(body string) string {
	if postedSeverity(body) != "" {
		_, body, _ = strings.Cut(strings.TrimSpace(body), "\n")
	}
	for line := range strings.Lines(body) {
		if line = strings.TrimSpace(line); line != "" && !strings.HasPrefix(line, "```") {
			return boundUTF8(line, maxFindingHeadlineBytes)
		}
	}
	return "(no text)"
}

// BoundPullRequestReview drops comments that cannot be posted, puts the worst
// severities first and keeps MaxPullRequestReviewComments, noting in the body how
// many were left out. It returns false if nothing is left to post.
func BoundPullRequestReview(req PullRequestReviewRequest) (PullRequestReviewRequest, bool) {
	if !gitrev.IsSHA40(req.CommitID) {
		return PullRequestReviewRequest{}, false
	}
	comments := make([]PullRequestReviewComment, 0, len(req.Comments))
	for _, c := range req.Comments {
		c.Body = strings.TrimSpace(c.Body)
		if gitrev.CheckRepoPath(c.Path) != nil || c.Line <= 0 || c.Body == "" {
			continue
		}
		if c.Side = strings.TrimSpace(c.Side); c.Side == "" {
			c.Side = "RIGHT"
		}
		comments = append(comments, c)
	}
	slices.SortStableFunc(comments, func(a, b PullRequestReviewComment) int {
		return cmp.Compare(severityRank(a.Severity), severityRank(b.Severity))
	})
	if len(comments) > MaxPullRequestReviewComments {
		comments = comments[:MaxPullRequestReviewComments]
	}
	omitted := len(req.Comments) - len(comments)

	summary := strings.TrimSpace(req.Body)
	if len(comments) == 0 && summary == "" && len(req.Unplaced) == 0 {
		return PullRequestReviewRequest{}, false
	}
	if summary == "" {
		summary = "Manvi automated pull request review."
	}
	if omitted > 0 {
		// First, because an oversized body loses its end.
		summary = fmt.Sprintf("_Note: %d additional review comment(s) were omitted due to limits or invalid paths._\n\n", omitted) + summary
	}
	return PullRequestReviewRequest{
		CommitID: req.CommitID,
		Event:    "COMMENT", // see ScrubPullRequestReviewRequest
		Body:     summary,
		Comments: comments,
		Unplaced: req.Unplaced,
	}, true
}

// PreparePullRequestReview turns a parsed review into the one to post: without
// findings already on the pull request, bounded, and scrubbed. Repeats go before
// the cap, so they cannot use up the room of findings not posted yet. Repeats and
// req.Unplaced are listed at the start of the body, because an oversized one
// loses its end. What makes two findings the same is a guess, so a reader has to
// be able to see one that was wrongly taken for a repeat.
//
// Earlier comments are listed only if some comment has a fingerprint. If the
// listing fails everything is posted: a repeat beats a lost finding. Comments in
// resolved threads do not count, if lister can also list threads. If that fails
// they do count, and the finding is still listed in the body. A nil lister does no
// lookup. The only error is a failed scrub, after which nothing
// may be posted; false means there is nothing to post.
func PreparePullRequestReview(ctx context.Context, lister ReviewCommentLister, owner, repo string, prNumber int, req PullRequestReviewRequest, scrubber *redact.Scrubber) (PullRequestReviewRequest, bool, error) {
	var repeated []PullRequestReviewComment
	hasFingerprint := slices.ContainsFunc(req.Comments, func(c PullRequestReviewComment) bool { return c.Fingerprint != "" })
	if lister != nil && hasFingerprint {
		listCtx, cancel := context.WithTimeout(ctx, reviewCommentListTimeout)
		existing, err := lister.ListPullRequestReviewComments(listCtx, owner, repo, prNumber)
		if threadLister, ok := lister.(ReviewThreadLister); ok && len(existing) > 0 {
			if threads, err := threadLister.ListPullRequestReviewThreads(listCtx, owner, repo, prNumber); err == nil {
				existing = WithoutResolved(existing, threads)
			}
		}
		cancel()
		if err == nil {
			req.Comments, repeated = splitRepeatedFindings(existing, req.Comments)
		}
	}
	bounded, ok := BoundPullRequestReview(req)
	if !ok {
		return PullRequestReviewRequest{}, false, nil
	}
	if len(repeated) > 0 {
		list, err := listFindings(ctx, "already open on this pull request were not posted again", repeated, scrubber)
		if err != nil {
			return PullRequestReviewRequest{}, false, err
		}
		bounded.Body = list + bounded.Body
	}
	if len(bounded.Unplaced) > 0 {
		// First of all: this text is posted nowhere else.
		list, err := listFindings(ctx, "could not be placed on a changed line and are listed here instead", bounded.Unplaced, scrubber)
		if err != nil {
			return PullRequestReviewRequest{}, false, err
		}
		bounded.Body = list + bounded.Body
	}
	scrubbed, err := ScrubPullRequestReviewRequest(ctx, bounded, scrubber)
	if err != nil {
		return PullRequestReviewRequest{}, false, err
	}
	return scrubbed, len(scrubbed.Comments) > 0 || scrubbed.Body != "", nil
}

// AgentReviewSummary is what the gate report says about the agent review. Like
// ProgressState it has no free text, only one enum and counts.
type AgentReviewSummary struct {
	Recommendation string // no_concerns_found, needs_review or changes_required
	// ReviewersTotal is 0 if the review does not say who took part.
	ReviewersFinished int
	ReviewersTotal    int
	NoReviewers       bool // the review says that no reviewer took part
	Blockers          int
	Majors            int
	Minors            int
	Nits              int
	FindingsOverCap   int // findings left out because a reviewer had too many
	ReviewersAtCap    int // reviewers that may have held findings back
	FilesReviewed     int
	FilesOmitted      int
	Unanchored        int // findings that could not be placed on a changed line
	Degraded          bool
}

const agentReviewHeading = "#### Agent review"

// AgentReviewSection renders the "Agent review" part of the gate report. An
// unknown recommendation is reported as missing, never as favourable.
func AgentReviewSection(s AgentReviewSummary) string {
	recommendation := "Not reported. Treat this as needing review."
	switch s.Recommendation {
	case "no_concerns_found":
		recommendation = "No concerns found"
	case "needs_review":
		recommendation = "Needs review by a person"
	case "changes_required":
		recommendation = "Changes required"
	}
	count := func(n int) int { return max(n, 0) }

	var b strings.Builder
	b.WriteString(agentReviewHeading + "\n\n")
	fmt.Fprintf(&b, "- **Recommendation:** %s\n", recommendation)
	switch finished := min(count(s.ReviewersFinished), s.ReviewersTotal); {
	case s.NoReviewers:
		b.WriteString("- **Reviewers:** none read this change; it had only automatic checks or a first pass\n")
	case s.ReviewersTotal > 0 && finished < s.ReviewersTotal:
		fmt.Fprintf(&b, "- **Reviewers:** %d of %d finished, so this review is incomplete\n", finished, s.ReviewersTotal)
	case s.ReviewersTotal > 0:
		fmt.Fprintf(&b, "- **Reviewers:** %d of %d finished\n", finished, s.ReviewersTotal)
	}
	fmt.Fprintf(&b, "- **Findings:** %d blocker, %d major, %d minor, %d nit\n",
		count(s.Blockers), count(s.Majors), count(s.Minors), count(s.Nits))
	if s.FindingsOverCap > 0 || s.ReviewersAtCap > 0 {
		fmt.Fprintf(&b, "- **Over the limit:** %d finding(s) were left out and %d reviewer(s) reached the limit, so findings may be missing\n",
			count(s.FindingsOverCap), count(s.ReviewersAtCap))
	}
	fmt.Fprintf(&b, "- **Files:** %d reviewed, %d not reviewed or only in part\n", count(s.FilesReviewed), count(s.FilesOmitted))
	if s.Unanchored > 0 {
		fmt.Fprintf(&b, "- **Without a line:** %d finding(s) could not be placed on a changed line and have no inline comment\n", s.Unanchored)
	}
	if s.Degraded {
		b.WriteString("- **Degraded:** the review ran with less than it asked for, so it may have missed something\n")
	}
	return b.String()
}

// InsertAgentReviewSection puts section right after the report's heading. Line 1
// must be StickyMarker and stays so. Over MaxCommentBytes the end of the report
// is cut, never the section.
func InsertAgentReviewSection(reportMarkdown, section string) (string, error) {
	rest, ok := strings.CutPrefix(reportMarkdown, StickyMarker+"\n")
	if !ok {
		return "", errors.New("report does not start with the sticky marker")
	}
	section = strings.TrimSpace(section)
	if section == "" {
		return reportMarkdown, nil
	}
	if strings.Contains(section, StickyMarker) || !utf8.ValidString(section) {
		return "", errors.New("invalid agent review section")
	}
	head := StickyMarker + "\n"
	if strings.HasPrefix(rest, "#") {
		heading, after, _ := strings.Cut(rest, "\n")
		head += heading + "\n"
		rest = after
	}
	if len(head)+len(section) > MaxCommentBytes/2 {
		return "", errors.New("agent review section is too long")
	}
	return enforceCommentCap(head + "\n" + section + "\n\n" + strings.TrimLeft(rest, "\n")), nil
}
