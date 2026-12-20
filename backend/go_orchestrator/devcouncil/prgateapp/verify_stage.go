package prgateapp

import (
	"context"
	"fmt"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// VerifyVerdictPassed matches Manvi's deterministic verifier passed verdict.
	VerifyVerdictPassed = "passed"
	// VerifyVerdictFailed matches Manvi's deterministic verifier failed verdict.
	VerifyVerdictFailed = "failed"
	// VerifyVerdictDegraded matches Manvi's deterministic verifier degraded verdict.
	VerifyVerdictDegraded = "degraded"
)

// VerifyGap is one privacy-safe Manvi verification finding.
type VerifyGap struct {
	ID       string `json:"id"`
	GapType  string `json:"gap_type"`
	Severity string `json:"severity"`
	Blocking bool   `json:"blocking"`
	Path     string `json:"path,omitempty"`
	Line     int    `json:"line,omitempty"`
}

// VerifyReport is the deterministic Manvi verification report modeled on
// `Manvi/manvi/devcouncil/verify.go:L49-L115` (passed, failed, degraded).
type VerifyReport struct {
	BaseSHA        string      `json:"base_sha"`
	HeadSHA        string      `json:"head_sha"`
	Verdict        string      `json:"verdict"` // passed | failed | degraded
	Passed         bool        `json:"passed"`
	ChangedFiles   []string    `json:"changed_files"`
	SensitivePaths []string    `json:"sensitive_paths,omitempty"`
	GatesRun       []string    `json:"gates_run,omitempty"`
	Gaps           []VerifyGap `json:"gaps,omitempty"`
	Degraded       []string    `json:"degraded,omitempty"`
}

// BlockingCount returns the number of blocking verification gaps.
func (r VerifyReport) BlockingCount() int {
	n := 0
	for _, g := range r.Gaps {
		if g.Blocking {
			n++
		}
	}
	return n
}

// runManviVerifyStage runs deterministic Manvi verification checks (`dcverify`
// content gates + range/policy gates) against the resolved `mergeBaseSHA..headSHA`
// range in the ephemeral checkout strictly AFTER installation credentials have
// been purged. Retained for unit test compatibility; production CLIRunner runs
// verification once in-process via devcouncil/prgate/pipeline.
func runManviVerifyStage(ctx context.Context, repoDir, baseSHA, headSHA, dcverifyBin string) (VerifyReport, verify.RangeResult, string) {
	var (
		mergeBaseSHA string
		state        verify.RangeState
		gitErr       error
	)
	git, gitSessErr := proc.NewGitSession(repoDir)
	if gitSessErr != nil {
		gitErr = gitSessErr
	} else {
		var mbErr error
		mergeBaseSHA, mbErr = gitrev.MergeBaseSession(ctx, git, baseSHA, headSHA)
		if mbErr != nil {
			gitErr = fmt.Errorf("merge-base(%s, %s): %w", baseSHA, headSHA, mbErr)
		} else {
			state, gitErr = verify.CollectRangeState(ctx, repoDir, mergeBaseSHA, headSHA)
		}
	}

	var rigorClient *dcverify.Client
	if strings.TrimSpace(dcverifyBin) != "" {
		rigorClient = dcverify.New(dcverifyBin, repoDir)
	}

	res := verify.RunRange(ctx, verify.RangeInput{
		Root:     repoDir,
		BaseSHA:  mergeBaseSHA,
		HeadSHA:  headSHA,
		GateMode: "enforce",
		State:    state,
		GitErr:   gitErr,
		Rigor:    rigorClient,
	})
	return deriveVerifyReportFromRange(baseSHA, headSHA, res, gitErr), res, mergeBaseSHA
}

// deriveVerifyReportFromRange converts a single-pass verify.RangeResult from
// the shared prgate/pipeline into a privacy-safe VerifyReport without
// re-running git range collection or dcverify.
func deriveVerifyReportFromRange(baseSHA, headSHA string, res verify.RangeResult, gitErr error) VerifyReport {
	report := VerifyReport{
		BaseSHA:      baseSHA,
		HeadSHA:      headSHA,
		Verdict:      VerifyVerdictDegraded,
		Passed:       false,
		ChangedFiles: []string{},
		Degraded:     []string{},
	}

	report.ChangedFiles = append([]string(nil), res.ChangedFiles...)
	report.SensitivePaths = append([]string(nil), res.SensitiveFiles...)
	report.GatesRun = append([]string(nil), res.RigorApplied...)

	for _, g := range res.Gaps {
		p := ""
		if g.File != nil {
			p = *g.File
		}
		if policy.SecretPathSpelling(p) {
			p = "[withheld-secret-path]"
		}
		line := 0
		if g.Line != nil {
			line = *g.Line
		}
		report.Gaps = append(report.Gaps, VerifyGap{
			ID:       g.ID,
			GapType:  g.GapType,
			Severity: g.Severity,
			Blocking: g.Blocking,
			Path:     p,
			Line:     line,
		})
	}

	if res.RigorError {
		code := res.RigorErrorCode
		if code == "" {
			code = verify.RangeErrDCVerifyFailed
		}
		report.Degraded = append(report.Degraded, code)
	}
	for _, d := range res.Degraded {
		if d.Code != "" {
			report.Degraded = append(report.Degraded, d.Code)
		}
	}
	if gitErr != nil && len(report.Degraded) == 0 {
		report.Degraded = append(report.Degraded, verify.RangeErrGitError)
	}

	sort.Strings(report.ChangedFiles)
	sort.Strings(report.SensitivePaths)
	sort.Strings(report.GatesRun)
	sort.Strings(report.Degraded)

	switch {
	case report.BlockingCount() > 0:
		report.Verdict = VerifyVerdictFailed
		report.Passed = false
	case len(report.Degraded) > 0 || res.RigorError || !res.Passed:
		report.Verdict = VerifyVerdictDegraded
		report.Passed = false
	default:
		report.Verdict = VerifyVerdictPassed
		report.Passed = true
	}
	return report
}

// deriveVerifyReportFromPRGate converts a prgate.Report into a VerifyReport
// when a legacy Runner (without SuiteRunner) is injected.
func deriveVerifyReportFromPRGate(baseSHA, headSHA string, report prgate.Report) VerifyReport {
	out := VerifyReport{
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		GatesRun:       append([]string(nil), report.GatesRun...),
		SensitivePaths: append([]string(nil), report.SensitivePaths...),
	}
	for _, f := range report.Findings {
		out.Gaps = append(out.Gaps, VerifyGap{
			ID:       f.ID,
			GapType:  f.GapType,
			Severity: f.Severity,
			Blocking: f.Blocking,
			Path:     f.Path,
			Line:     f.Line,
		})
	}
	for _, d := range report.Degraded {
		if d.Code != "" {
			out.Degraded = append(out.Degraded, d.Code)
		}
	}
	if report.Outcome == prgate.OutcomeError && len(out.Degraded) == 0 {
		code := report.ErrorCode
		if code == "" {
			code = "verification_error"
		}
		out.Degraded = append(out.Degraded, code)
	}
	switch {
	case out.BlockingCount() > 0 || report.Summary.BlockingFindings > 0 || report.Outcome == prgate.OutcomeFailure:
		out.Verdict = VerifyVerdictFailed
		out.Passed = false
	case len(out.Degraded) > 0 || report.Summary.Degraded > 0 || report.Outcome != prgate.OutcomeSuccess:
		out.Verdict = VerifyVerdictDegraded
		out.Passed = false
	default:
		out.Verdict = VerifyVerdictPassed
		out.Passed = true
	}
	return out
}

// buildVerifyCheckRun renders a privacy-safe, fail-closed `devcouncil/verify` Check Run.
// Degraded or failed runs ALWAYS conclude as `failure` — never `neutral` or `success`.
func (s *Server) buildVerifyCheckRun(ctx context.Context, headSHA string, report VerifyReport) CheckRunRequest {
	blocking := report.BlockingCount()
	isDegraded := report.Verdict == VerifyVerdictDegraded || len(report.Degraded) > 0

	// CRITICAL INVARIANT: Degraded NEVER maps to `neutral` or `success`.
	conclusion := "failure"
	if report.Verdict == VerifyVerdictPassed && report.Passed && !isDegraded && blocking == 0 {
		conclusion = "success"
	}

	var title string
	switch {
	case isDegraded:
		title = fmt.Sprintf("DevCouncil Verify: degraded (%d incomplete check(s); failing closed)", max(len(report.Degraded), 1))
	case conclusion == "success":
		title = fmt.Sprintf("DevCouncil Verify: passed (%d file(s) verified)", len(report.ChangedFiles))
	default:
		title = fmt.Sprintf("DevCouncil Verify: blocked (%d blocking finding(s))", max(blocking, 1))
	}

	var b strings.Builder
	b.WriteString("### DevCouncil Manvi Verification\n\n")
	fmt.Fprintf(&b, "- **Verdict:** `%s` (`%s`)\n", sanitizeCode(report.Verdict), VerifyCheckRunName)
	if len(headSHA) >= 12 {
		fmt.Fprintf(&b, "- **Commit:** `%s`\n", headSHA[:12])
	}
	if len(report.GatesRun) > 0 {
		safeGates := make([]string, 0, len(report.GatesRun))
		for _, g := range report.GatesRun {
			safeGates = append(safeGates, "`"+sanitizeCode(g)+"`")
		}
		fmt.Fprintf(&b, "- **Gates run:** %s\n", strings.Join(safeGates, ", "))
	}

	b.WriteString("\n| Metric | Count |\n| --- | ---: |\n")
	fmt.Fprintf(&b, "| Changed files | %d |\n", len(report.ChangedFiles))
	fmt.Fprintf(&b, "| Blocking findings | %d |\n", blocking)
	fmt.Fprintf(&b, "| Sensitive paths | %d |\n", len(report.SensitivePaths))
	fmt.Fprintf(&b, "| Degraded checks | %d |\n", len(report.Degraded))

	if len(report.Gaps) > 0 {
		b.WriteString("\n#### Findings\n\n")
		b.WriteString("| Severity | Blocking | Gate | Location | Summary |\n| --- | --- | --- | --- | --- |\n")
		limit := len(report.Gaps)
		if limit > prgate.MaxMarkdownRows {
			limit = prgate.MaxMarkdownRows
		}
		for i := 0; i < limit; i++ {
			g := report.Gaps[i]
			loc := prgate.EscapeMarkdownLocation(g.Path, g.Line, true)
			blockStr := "no"
			if g.Blocking {
				blockStr = "yes"
			}
			fmt.Fprintf(&b, "| `%s` | %s | `%s` | %s | %s |\n",
				sanitizeCode(g.Severity), blockStr, sanitizeCode(g.GapType), loc, prgate.FixedGapMessage(g.GapType))
		}
	}

	if len(report.Degraded) > 0 {
		b.WriteString("\n#### Degraded Checks (Failing Closed)\n\n")
		for _, code := range report.Degraded {
			fmt.Fprintf(&b, "- `%s`: %s\n", sanitizeCode(code), prgate.FixedDegradedMessage(code))
		}
	}

	summary := b.String()
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
	if err != nil {
		return CheckRunRequest{
			Name:       VerifyCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Verify: egress scrubbing failed (failing closed)",
				Summary: "Egress redaction failed while rendering the Manvi verification summary; failing closed.",
			},
		}
	}
	summary = enforceMaxSummaryBytes(scrubbed)

	var annotations []CheckRunAnnotation
	for _, g := range report.Gaps {
		if len(annotations) >= MaxCheckRunAnnotations {
			break
		}
		if g.Path == "" || g.Path == "[withheld-secret-path]" {
			continue
		}
		if gitrev.CheckRepoPath(g.Path) != nil {
			continue
		}
		line := g.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		if g.Blocking {
			level = "failure"
		}
		annotations = append(annotations, CheckRunAnnotation{
			Path:            g.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           "devcouncil/verify/" + sanitizeCode(g.GapType),
			Message:         sanitizeAnnotationText(prgate.FixedGapMessage(g.GapType)),
		})
	}

	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:       title,
			Summary:     summary,
			Annotations: annotations,
		},
	}
}

func buildDegradedVerifyCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil Verify: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}

func (s *Server) buildShortCircuitedVerifyCheckRun(ctx context.Context, headSHA string, dedup DedupReport) CheckRunRequest {
	summary := formatShortCircuitSummary("DevCouncil Manvi Verification", VerifyCheckRunName, headSHA, dedup)
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
	if err != nil {
		return CheckRunRequest{
			Name:       VerifyCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Verify: blocked by Stage 1 PR Dedup collision (failing closed)",
				Summary: "Verification skipped due to a blocking Stage 1 PR Dedup collision; failing closed.",
			},
		}
	}
	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral or success
		Output: CheckRunOutput{
			Title:   "DevCouncil Verify: blocked by Stage 1 PR Dedup collision",
			Summary: enforceMaxSummaryBytes(scrubbed),
		},
	}
}
