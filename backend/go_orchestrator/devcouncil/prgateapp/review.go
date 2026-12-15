package prgateapp

import (
	"context"
	"errors"
	"fmt"
	"sort"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

const (
	// OpWorkReviewPR is the Manvi serve operation for metered pull request reviews.
	OpWorkReviewPR = "work.review.pr"

	maxRedactedReviewDiffBytes    = 128 << 10
	maxRedactedReviewSnippetBytes = 4096
	maxInlineCommentBodyBytes     = 2000
	maxNonDiffBodyFindings        = 50
)

// PRDevMapSlice mirrors Manvi's `work.review.pr` DevMap call-graph slice wire shape.
type PRDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// PRReviewBudgetEnvelope mirrors Manvi's `work.review.pr` budget envelope wire shape.
type PRReviewBudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	LedgerPath      string `json:"ledger_path,omitempty"`
	RunID           string `json:"run_id,omitempty"`
	EnvelopeToken   string `json:"envelope_token,omitempty"`
}

// PRInlineComment mirrors Manvi's `work.review.pr` structured inline comment shape.
type PRInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// ManviReviewRequest is the redacted request sent to Manvi's `work.review.pr` handler.
type ManviReviewRequest struct {
	Repository     string                 `json:"repository"`
	PullNumber     int                    `json:"pull_number"`
	BaseSHA        string                 `json:"base_sha"`
	HeadSHA        string                 `json:"head_sha"`
	Diff           string                 `json:"diff,omitempty"`
	DevMapSlices   []PRDevMapSlice        `json:"devmap_slices,omitempty"`
	BudgetEnvelope PRReviewBudgetEnvelope `json:"budget_envelope"`
}

// ManviReviewResult is the signed response returned by Manvi's `work.review.pr` handler.
type ManviReviewResult struct {
	OK              bool              `json:"ok"`
	ReviewRecord    dc.ReviewRecord   `json:"review_record"`
	Comments        []PRInlineComment `json:"comments,omitempty"`
	Summary         string            `json:"summary"`
	ReviewedHeadSHA string            `json:"reviewed_head_sha"`
}

// ManviReviewer abstracts invoking Manvi's `work.review.pr` operation.
type ManviReviewer interface {
	ReviewPR(ctx context.Context, req ManviReviewRequest) (ManviReviewResult, error)
}

// PRReviewConfig configures opt-in, consented Manvi signed PR reviews and
// GitHub inline review publishing.
type PRReviewConfig struct {
	// Enabled turns on Manvi PR review execution for consented repositories.
	Enabled bool
	// PublishInlineReviews posts verified inline review comments via
	// `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
	PublishInlineReviews bool
	// ConsentedRepos is the explicit allowlist of `owner/repo` repositories
	// that have opted into metered Manvi PR reviews. Empty means no repository
	// is consented (fail-closed).
	ConsentedRepos []string
	// Reviewer executes Manvi `work.review.pr`. Required when Enabled is true.
	Reviewer ManviReviewer
	// TrustedSigners holds the Ed25519 public keys trusted to sign
	// `dc.ReviewRecord` responses. Required when Enabled is true (fail-closed).
	TrustedSigners dc.ReviewSigners
	// BudgetEnvelope bounds LLM spend for each `work.review.pr` call.
	BudgetEnvelope PRReviewBudgetEnvelope
	// SliceOptions configures `devmap slice-pr` on the ephemeral checkout.
	SliceOptions devmap.SlicePROptions
	// MaxInlineComments caps inline comments per review (defaults to and never
	// exceeds prgate.MaxReviewComments).
	MaxInlineComments int
}

// ConsentGranted reports whether `owner/repo` has explicit consent configured.
func (c *PRReviewConfig) ConsentGranted(owner, repo string) bool {
	if c == nil || !c.Enabled {
		return false
	}
	target := strings.ToLower(strings.TrimSpace(owner) + "/" + strings.TrimSpace(repo))
	if target == "/" {
		return false
	}
	for _, allowed := range c.ConsentedRepos {
		if strings.ToLower(strings.TrimSpace(allowed)) == target {
			return true
		}
	}
	return false
}

func (c *PRReviewConfig) maxInlineComments() int {
	if c == nil || c.MaxInlineComments <= 0 || c.MaxInlineComments > prgate.MaxReviewComments {
		return prgate.MaxReviewComments
	}
	return c.MaxInlineComments
}

// scrubEgressFailClosed scrubs text using the configured dcredact Scrubber
// (or built-in redaction when Scrubber is nil), failing closed on any error.
func scrubEgressFailClosed(ctx context.Context, scrubber *redact.Scrubber, text string) (string, error) {
	if text == "" {
		return "", nil
	}
	if scrubber == nil {
		scrubber = &redact.Scrubber{}
	}
	out, err := scrubber.Scrub(ctx, text)
	if err != nil {
		return "", fmt.Errorf("egress scrub failed: %w", err)
	}
	return out, nil
}

// buildRedactedReviewRequest converts an InternalReviewSlice into a redacted,
// secret-path-filtered ManviReviewRequest suitable for `work.review.pr`.
// Secret paths (`policy.SecretPathSpelling`) are withheld completely, and all
// diff patches and snippets are scrubbed fail-closed via dcredact.
func buildRedactedReviewRequest(
	ctx context.Context,
	slice *InternalReviewSlice,
	scrubber *redact.Scrubber,
	budget PRReviewBudgetEnvelope,
) (ManviReviewRequest, error) {
	if slice == nil || slice.Slice == nil {
		return ManviReviewRequest{}, errors.New("internal review slice is missing")
	}

	req := ManviReviewRequest{
		Repository:     slice.Owner + "/" + slice.Repo,
		PullNumber:     slice.PullNumber,
		BaseSHA:        slice.BaseSHA,
		HeadSHA:        slice.HeadSHA,
		BudgetEnvelope: budget,
	}

	// Build bounded, redacted unified diff from non-secret hunks.
	var diffBuf strings.Builder
	for _, h := range slice.Slice.Hunks {
		if h.FilePath == "" || policy.SecretPathSpelling(h.FilePath) || gitrev.CheckRepoPath(h.FilePath) != nil {
			continue
		}
		scrubbedPatch, err := scrubEgressFailClosed(ctx, scrubber, h.Patch)
		if err != nil {
			return ManviReviewRequest{}, err
		}
		scrubbedHeader, err := scrubEgressFailClosed(ctx, scrubber, h.Header)
		if err != nil {
			return ManviReviewRequest{}, err
		}
		block := fmt.Sprintf("--- a/%s\n+++ b/%s\n%s\n%s\n", h.FilePath, h.FilePath, scrubbedHeader, scrubbedPatch)
		if diffBuf.Len()+len(block) > maxRedactedReviewDiffBytes {
			break
		}
		diffBuf.WriteString(block)
	}
	req.Diff = diffBuf.String()

	// Build per-file DevMap call-graph slices, withholding secret paths.
	byFile := make(map[string]*PRDevMapSlice)
	ensureSlice := func(path string) *PRDevMapSlice {
		if path == "" || policy.SecretPathSpelling(path) || gitrev.CheckRepoPath(path) != nil {
			return nil
		}
		s, ok := byFile[path]
		if !ok {
			s = &PRDevMapSlice{Path: path}
			byFile[path] = s
		}
		return s
	}

	for _, sym := range slice.Slice.Symbols {
		s := ensureSlice(sym.FilePath)
		if s == nil {
			continue
		}
		if sym.QualifiedName != "" {
			s.ImpactedSymbols = appendUniqueBounded(s.ImpactedSymbols, sym.QualifiedName, 32)
		}
		if sym.Body != "" && len(s.Snippet) < maxRedactedReviewSnippetBytes {
			scrubbed, err := scrubEgressFailClosed(ctx, scrubber, sym.Body)
			if err != nil {
				return ManviReviewRequest{}, err
			}
			s.Snippet = appendBoundedSnippet(s.Snippet, scrubbed, maxRedactedReviewSnippetBytes)
		}
	}

	for _, caller := range slice.Slice.Callers {
		if caller.FilePath == "" || policy.SecretPathSpelling(caller.FilePath) || gitrev.CheckRepoPath(caller.FilePath) != nil {
			continue
		}
		loc := caller.FilePath
		if caller.StartLine > 0 {
			loc = fmt.Sprintf("%s:%d", caller.FilePath, caller.StartLine)
		}
		if caller.QualifiedName != "" {
			loc += " (" + caller.QualifiedName + ")"
		}
		for _, s := range byFile {
			s.Callers = appendUniqueBounded(s.Callers, loc, prgate.MaxFindingCallers)
		}
	}

	paths := make([]string, 0, len(byFile))
	for p := range byFile {
		paths = append(paths, p)
	}
	sort.Strings(paths)
	for _, p := range paths {
		s := byFile[p]
		sort.Strings(s.ImpactedSymbols)
		sort.Strings(s.Callers)
		req.DevMapSlices = append(req.DevMapSlices, *s)
	}
	return req, nil
}

// verifySignedReviewRecord validates a Manvi `work.review.pr` result and
// verifies the `dc.ReviewRecord` Ed25519 signature against trusted keys
// fail-closed.
func verifySignedReviewRecord(res ManviReviewResult, expectedHeadSHA string, trusted dc.ReviewSigners) error {
	if !res.OK {
		return errors.New("manvi work.review.pr returned ok=false")
	}
	if strings.TrimSpace(res.ReviewedHeadSHA) != "" && expectedHeadSHA != "" && res.ReviewedHeadSHA != expectedHeadSHA {
		return fmt.Errorf("manvi review head_sha mismatch: got %q, want %q", res.ReviewedHeadSHA, expectedHeadSHA)
	}
	if err := res.ReviewRecord.Validate(); err != nil {
		return fmt.Errorf("invalid review record: %w", err)
	}
	if err := res.ReviewRecord.VerifySignature(trusted); err != nil {
		return fmt.Errorf("review record signature verification failed: %w", err)
	}
	return nil
}

// hasOpenBlockerReviewFinding reports whether a verified dc.ReviewRecord has
// any open blocker-severity findings.
func hasOpenBlockerReviewFinding(rec dc.ReviewRecord) bool {
	for _, f := range rec.Findings {
		if f.Severity == dc.SeverityBlocker && f.Resolution == dc.ResolutionOpen {
			return true
		}
	}
	return false
}

// diffLineIndex tracks which (file, right-side line) pairs are present in the
// PR diff hunks and therefore valid targets for GitHub inline review comments.
type diffLineIndex struct {
	lines map[string]map[int]struct{}
}

func buildDiffLineIndex(slice *InternalReviewSlice) diffLineIndex {
	idx := diffLineIndex{lines: make(map[string]map[int]struct{})}
	if slice == nil || slice.Slice == nil {
		return idx
	}
	for _, h := range slice.Slice.Hunks {
		if h.FilePath == "" || policy.SecretPathSpelling(h.FilePath) || gitrev.CheckRepoPath(h.FilePath) != nil {
			continue
		}
		if h.DeletionOnly || h.NewStart <= 0 || h.NewLines <= 0 {
			continue
		}
		fileLines, ok := idx.lines[h.FilePath]
		if !ok {
			fileLines = make(map[int]struct{})
			idx.lines[h.FilePath] = fileLines
		}
		if strings.TrimSpace(h.Patch) != "" {
			lineNum := h.NewStart
			for _, rawLine := range strings.Split(h.Patch, "\n") {
				if strings.HasPrefix(rawLine, "@@") || strings.HasPrefix(rawLine, `\`) {
					continue
				}
				if strings.HasPrefix(rawLine, "-") {
					continue
				}
				if strings.HasPrefix(rawLine, "+") || strings.HasPrefix(rawLine, " ") {
					fileLines[lineNum] = struct{}{}
					lineNum++
				}
			}
			// Fallback if patch lacked standard unified prefixes.
			if len(fileLines) == 0 {
				for l := h.NewStart; l < h.NewStart+h.NewLines; l++ {
					fileLines[l] = struct{}{}
				}
			}
		} else {
			for l := h.NewStart; l < h.NewStart+h.NewLines; l++ {
				fileLines[l] = struct{}{}
			}
		}
	}
	return idx
}

func (d diffLineIndex) hasLine(path string, line int) bool {
	if path == "" || line <= 0 || policy.SecretPathSpelling(path) {
		return false
	}
	fileLines, ok := d.lines[path]
	if !ok {
		return false
	}
	_, exists := fileLines[line]
	return exists
}

// parseFindingLocation parses locations like "pkg/foo.go:42" or "pkg/foo.go:42-50"
// into (path, line). Returns ("", 0) when unparseable or unsafe.
func parseFindingLocation(loc string) (string, int) {
	loc = strings.TrimSpace(loc)
	if loc == "" {
		return "", 0
	}
	// Strip optional leading/trailing backticks.
	loc = strings.Trim(loc, "`")
	colon := strings.LastIndex(loc, ":")
	if colon <= 0 {
		if gitrev.CheckRepoPath(loc) == nil {
			return loc, 0
		}
		return "", 0
	}
	path := strings.TrimSpace(loc[:colon])
	linePart := strings.TrimSpace(loc[colon+1:])
	if dash := strings.IndexByte(linePart, '-'); dash > 0 {
		linePart = linePart[:dash]
	}
	line, err := strconv.Atoi(linePart)
	if err != nil || line < 0 {
		line = 0
	}
	if gitrev.CheckRepoPath(path) != nil {
		return "", 0
	}
	return path, line
}

// buildInlinePullRequestReview maps verified `dc.ReviewFinding` entries and
// deduplicated DevMap `prgate.FindingItem` entries to GitHub inline review
// comments when anchored in the PR diff, placing non-diff or overflow findings
// in the review body. All output is sanitized against Markdown injection and
// scrubbed fail-closed via `dcredact` before returning.
func buildInlinePullRequestReview(
	ctx context.Context,
	headSHA string,
	slice *InternalReviewSlice,
	reviewRes ManviReviewResult,
	prReport *prgate.Report,
	scrubber *redact.Scrubber,
	maxInline int,
) (PullRequestReviewRequest, error) {
	if maxInline <= 0 || maxInline > prgate.MaxReviewComments {
		maxInline = prgate.MaxReviewComments
	}
	diffIdx := buildDiffLineIndex(slice)

	// Index structured comments by (path, line) to enrich ReviewRecord findings.
	commentByAnchor := make(map[string]PRInlineComment, len(reviewRes.Comments))
	for _, c := range reviewRes.Comments {
		if c.Path == "" || c.Line <= 0 || policy.SecretPathSpelling(c.Path) {
			continue
		}
		key := fmt.Sprintf("%s:%d", c.Path, c.Line)
		if _, exists := commentByAnchor[key]; !exists {
			commentByAnchor[key] = c
		}
	}

	var (
		inlineComments []PullRequestReviewComment
		nonDiffLines   []string
		seenInline     = make(map[string]struct{})
	)

	addFinding := func(path string, line int, severity, sourceLabel, body string) {
		if policy.SecretPathSpelling(path) {
			// Secret paths are withheld from inline anchors and reported only
			// with a redacted placeholder in the review body.
			if len(nonDiffLines) < maxNonDiffBodyFindings {
				nonDiffLines = append(nonDiffLines, fmt.Sprintf("- **%s** (%s) at `%s`: finding on withheld secret path",
					sanitizeInlineMarkdown(severity), sanitizeInlineMarkdown(sourceLabel), policy.WithheldSecretPath))
			}
			return
		}
		cleanBody := truncateBytes(sanitizeInlineMarkdown(body), maxInlineCommentBodyBytes)
		if cleanBody == "" {
			return
		}
		if diffIdx.hasLine(path, line) && len(inlineComments) < maxInline {
			dedupKey := fmt.Sprintf("%s:%d|%s", path, line, cleanBody)
			if _, dup := seenInline[dedupKey]; dup {
				return
			}
			seenInline[dedupKey] = struct{}{}
			inlineComments = append(inlineComments, PullRequestReviewComment{
				Path: path,
				Line: line,
				Side: "RIGHT",
				Body: fmt.Sprintf("**[%s]** (%s) %s", sanitizeInlineMarkdown(severity), sanitizeInlineMarkdown(sourceLabel), cleanBody),
			})
			return
		}
		if len(nonDiffLines) < maxNonDiffBodyFindings {
			locStr := prgate.EscapeMarkdownLocation(path, line, true)
			if locStr == "—" {
				nonDiffLines = append(nonDiffLines, fmt.Sprintf("- **%s** (%s): %s",
					sanitizeInlineMarkdown(severity), sanitizeInlineMarkdown(sourceLabel), cleanBody))
			} else {
				nonDiffLines = append(nonDiffLines, fmt.Sprintf("- **%s** (%s) at %s: %s",
					sanitizeInlineMarkdown(severity), sanitizeInlineMarkdown(sourceLabel), locStr, cleanBody))
			}
		}
	}

	// 1. Verified Manvi dc.ReviewRecord findings.
	for _, f := range reviewRes.ReviewRecord.Findings {
		if f.Resolution == dc.ResolutionFixed {
			continue
		}
		path, line := parseFindingLocation(f.Location)
		text := f.Summary
		if path != "" && line > 0 {
			if c, ok := commentByAnchor[fmt.Sprintf("%s:%d", path, line)]; ok && strings.TrimSpace(c.Body) != "" {
				text = c.Body
			}
		}
		if f.Resolution == dc.ResolutionContested && strings.TrimSpace(f.Note) != "" {
			text += " (contested: " + strings.TrimSpace(f.Note) + ")"
		}
		addFinding(path, line, string(f.Severity), "manvi-review", text)
	}

	// 2. Deduplicated DevMap / PR Gate findings with redacted evidence.
	if prReport != nil {
		for _, f := range prReport.Findings {
			var parts []string
			if f.Symbol != "" {
				parts = append(parts, "symbol `"+prgate.EscapeMarkdownIdentifier(f.Symbol, false)+"`")
			}
			if f.EvidenceSummary != "" {
				parts = append(parts, f.EvidenceSummary)
			} else {
				parts = append(parts, f.GapType)
			}
			if len(f.Callers) > 0 {
				var callers []string
				for _, c := range f.Callers {
					if policy.SecretPathSpelling(c) {
						callers = append(callers, "`"+policy.WithheldSecretPath+"`")
					} else {
						callers = append(callers, "`"+prgate.EscapeMarkdownIdentifier(c, false)+"`")
					}
				}
				parts = append(parts, "callers: "+strings.Join(callers, ", "))
			}
			addFinding(f.Path, f.Line, f.Severity, "devmap/"+f.GapType, strings.Join(parts, " — "))
		}
	}

	// Assemble review summary body.
	var bodyBuf strings.Builder
	bodyBuf.WriteString("### DevCouncil + Manvi Signed PR Review\n\n")
	if len(headSHA) >= 12 {
		fmt.Fprintf(&bodyBuf, "- **Commit:** `%s`\n", headSHA[:12])
	}
	fmt.Fprintf(&bodyBuf, "- **Signer key:** `%s` (Ed25519 verified)\n", prgate.EscapeMarkdownIdentifier(reviewRes.ReviewRecord.KeyID, false))
	fmt.Fprintf(&bodyBuf, "- **Inline comments:** %d\n", len(inlineComments))
	if summary := strings.TrimSpace(reviewRes.Summary); summary != "" {
		bodyBuf.WriteString("\n")
		bodyBuf.WriteString(truncateBytes(sanitizeInlineMarkdown(summary), 4000))
		bodyBuf.WriteString("\n")
	}
	if len(nonDiffLines) > 0 {
		bodyBuf.WriteString("\n#### Additional Findings (Non-Diff / Summary)\n\n")
		for _, line := range nonDiffLines {
			bodyBuf.WriteString(line)
			bodyBuf.WriteByte('\n')
		}
	}

	finalBody := truncateBytes(bodyBuf.String(), prgate.MaxCommentBytes-512)
	scrubbedBody, err := scrubEgressFailClosed(ctx, scrubber, finalBody)
	if err != nil {
		return PullRequestReviewRequest{}, fmt.Errorf("scrub PR review body: %w", err)
	}

	for i := range inlineComments {
		scrubbed, err := scrubEgressFailClosed(ctx, scrubber, inlineComments[i].Body)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub inline comment %d: %w", i, err)
		}
		inlineComments[i].Body = scrubbed
	}

	return PullRequestReviewRequest{
		CommitID: headSHA,
		Body:     scrubbedBody,
		Event:    "COMMENT",
		Comments: inlineComments,
	}, nil
}

func sanitizeInlineMarkdown(s string) string {
	s = strings.TrimSpace(s)
	if s == "" {
		return ""
	}
	// Prevent raw HTML/script injection and fenced-code breakouts.
	s = strings.ReplaceAll(s, "\r\n", " ")
	s = strings.ReplaceAll(s, "\n", " ")
	s = strings.ReplaceAll(s, "\r", " ")
	s = strings.ReplaceAll(s, "```", "'''")
	s = strings.ReplaceAll(s, "<", "&lt;")
	s = strings.ReplaceAll(s, ">", "&gt;")
	return strings.TrimSpace(s)
}

func truncateBytes(s string, max int) string {
	if max <= 0 || len(s) <= max {
		return s
	}
	if max <= 3 {
		return s[:max]
	}
	return s[:max-3] + "..."
}

func appendUniqueBounded(dst []string, val string, max int) []string {
	for _, existing := range dst {
		if existing == val {
			return dst
		}
	}
	if len(dst) >= max {
		return dst
	}
	return append(dst, val)
}

func appendBoundedSnippet(existing, addition string, max int) string {
	if addition == "" || len(existing) >= max {
		return existing
	}
	if existing != "" {
		existing += "\n"
	}
	remaining := max - len(existing)
	if remaining <= 0 {
		return existing
	}
	if len(addition) > remaining {
		addition = addition[:remaining]
	}
	return existing + addition
}
