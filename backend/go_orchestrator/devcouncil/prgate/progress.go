package prgate

import (
	"errors"
	"fmt"
	"net/url"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

// ProgressStage is one step of a pull request review, in a closed set.
type ProgressStage string

// The stages a review can go through, in the order they normally run.
const (
	StagePrepare    ProgressStage = "prepare"
	StageDuplicates ProgressStage = "duplicates"
	StageRigor      ProgressStage = "rigor"
	StageMap        ProgressStage = "map"
	StageEvaluate   ProgressStage = "evaluate"
	StageAgent      ProgressStage = "agent"
	StagePublish    ProgressStage = "publish"
)

// ProgressKind says what a progress comment reports. None of them is a result.
type ProgressKind string

const (
	ProgressWorking    ProgressKind = "working"
	ProgressIncomplete ProgressKind = "incomplete"
	ProgressSuperseded ProgressKind = "superseded"
)

// ProgressStyle selects how a progress comment looks.
type ProgressStyle string

const (
	ProgressAnimated ProgressStyle = "animated"
	ProgressText     ProgressStyle = "text"
	ProgressOff      ProgressStyle = "off"
)

// ParseProgressStyle parses a configured style. Unset means off, so a caller
// that never asked for progress never writes any.
func ParseProgressStyle(raw string) (ProgressStyle, error) {
	switch s := ProgressStyle(strings.TrimSpace(raw)); s {
	case "":
		return ProgressOff, nil
	case ProgressAnimated, ProgressText, ProgressOff:
		return s, nil
	default:
		return ProgressOff, fmt.Errorf("invalid progress style %.40q (want animated, text or off)", raw)
	}
}

// AgentPhase is what the agent review is doing, in a closed set. The empty
// value means it was not reported.
type AgentPhase string

const (
	AgentPhaseScope     AgentPhase = "scope"
	AgentPhaseGate      AgentPhase = "gate"
	AgentPhaseTriage    AgentPhase = "triage"
	AgentPhaseContext   AgentPhase = "context"
	AgentPhaseReviewing AgentPhase = "reviewing"
	AgentPhasePlacing   AgentPhase = "placing"
	AgentPhaseSigning   AgentPhase = "signing"
)

const (
	// MaxProgressReviewers and MaxProgressFindings bound the counts a progress
	// comment will print. Anything larger is a broken report, not a review.
	MaxProgressReviewers = 64
	MaxProgressFindings  = 1000

	// progressImageBase is public and never changes for a given version folder,
	// so private repositories can show the images and GitHub may cache them.
	progressImageBase = "https://raw.githubusercontent.com/bharathvbcr/DevCouncil/main/docs/assets/pr-review/v1/"

	progressNoRunID = "0"
)

// AgentProgress is how far the agent review has got.
type AgentProgress struct {
	Phase          AgentPhase
	ReviewersDone  int
	ReviewersTotal int
	FindingsSoFar  int
}

// Validate rejects an unknown phase and any count out of range.
func (p AgentProgress) Validate() error {
	if p.Phase != "" && agentPhaseText(p.Phase) == "" {
		return errors.New("progress: unknown agent phase")
	}
	if p.ReviewersTotal < 0 || p.ReviewersTotal > MaxProgressReviewers ||
		p.ReviewersDone < 0 || p.ReviewersDone > p.ReviewersTotal {
		return errors.New("progress: reviewer count out of range")
	}
	if p.FindingsSoFar < 0 || p.FindingsSoFar > MaxProgressFindings {
		return errors.New("progress: finding count out of range")
	}
	return nil
}

// ProgressState is everything a progress comment can say. It has no free text
// on purpose: a pull request title, branch, path or model output has no field
// to arrive in.
type ProgressState struct {
	HeadSHA string
	Kind    ProgressKind
	Style   ProgressStyle
	Plan    []ProgressStage
	Current ProgressStage
	Agent   AgentProgress
	RunURL  string // from BuildRunURL; optional
	RunID   string // decimal digits; optional
}

// ProgressMarker is the machine-readable second line of a progress comment.
type ProgressMarker struct {
	Kind    ProgressKind
	HeadSHA string
	RunID   string // "0" when the run was not known
}

var (
	progressMarkerRE = lazyRegexp(`^<!-- devcouncil:pr-gate-progress v1 state=(working|incomplete|superseded) head=([0-9a-f]{40}) run=(0|[1-9][0-9]{0,19}) -->$`)
	resultMarkerRE   = lazyRegexp(`^<!-- devcouncil:pr-gate-result v1 head=([0-9a-f]{40}) run=(0|[1-9][0-9]{0,19}) -->$`)
	ownMarkerLineRE  = lazyRegexp(`^<!-- devcouncil:[a-z][a-z-]* -->$`)
	progressRunIDRE  = lazyRegexp(`^[1-9][0-9]{0,19}$`)
	// The run URL lands in a Markdown link, so its alphabet is closed.
	progressRunURLRE = lazyRegexp(`^https?://[A-Za-z0-9.\-]+(?::[0-9]{1,5})?/[A-Za-z0-9._\-]+/[A-Za-z0-9._\-]+/actions/runs/[1-9][0-9]{0,19}$`)
)

func progressStageLabel(s ProgressStage) string {
	switch s {
	case StagePrepare:
		return "Prepare the checkout"
	case StageDuplicates:
		return "Look for duplicate work"
	case StageRigor:
		return "Verify the changed lines"
	case StageMap:
		return "Map callers and affected tests"
	case StageEvaluate:
		return "Evaluate the gate"
	case StageAgent:
		return "Agent review"
	case StagePublish:
		return "Publish the result"
	default:
		return ""
	}
}

func agentPhaseText(p AgentPhase) string {
	switch p {
	case AgentPhaseScope:
		return "working out what changed"
	case AgentPhaseGate:
		return "running deterministic checks"
	case AgentPhaseTriage:
		return "first-pass triage"
	case AgentPhaseContext:
		return "gathering context"
	case AgentPhaseReviewing:
		return "reviewers are reading the change"
	case AgentPhasePlacing:
		return "placing findings on lines"
	case AgentPhaseSigning:
		return "signing the review"
	default:
		return ""
	}
}

func (s ProgressState) validate() error {
	if !gitrev.IsSHA40(s.HeadSHA) {
		return errors.New("progress: head SHA is not 40 lowercase hex characters")
	}
	switch s.Kind {
	case ProgressWorking, ProgressIncomplete, ProgressSuperseded:
	default:
		return errors.New("progress: unknown kind")
	}
	switch s.Style {
	case ProgressAnimated, ProgressText:
	default:
		return errors.New("progress: style must be animated or text to render")
	}
	for i, stage := range s.Plan {
		if progressStageLabel(stage) == "" {
			return errors.New("progress: unknown stage in plan")
		}
		if slices.Contains(s.Plan[:i], stage) {
			return errors.New("progress: repeated stage in plan")
		}
	}
	// A run that never started has no stage to name; a working one always does.
	if (s.Current != "" || s.Kind == ProgressWorking) && !slices.Contains(s.Plan, s.Current) {
		return errors.New("progress: current stage is not in the plan")
	}
	if err := s.Agent.Validate(); err != nil {
		return err
	}
	if s.RunID != "" && s.RunID != progressNoRunID && !progressRunIDRE().MatchString(s.RunID) {
		return errors.New("progress: invalid run ID")
	}
	if s.RunURL != "" {
		if !progressRunURLRE().MatchString(s.RunURL) {
			return errors.New("progress: invalid run URL")
		}
		if _, err := validateHTTPSOrLoopbackURL(s.RunURL, "run URL"); err != nil {
			return errors.New("progress: invalid run URL")
		}
	}
	return nil
}

func progressMarkerLine(s ProgressState) string {
	runID := s.RunID
	if runID == "" {
		runID = progressNoRunID
	}
	return fmt.Sprintf("<!-- devcouncil:pr-gate-progress v1 state=%s head=%s run=%s -->", s.Kind, s.HeadSHA, runID)
}

// RenderProgress renders the whole sticky comment for a review that has not
// produced a result: StickyMarker on line 1, the progress marker on line 2.
// It returns an error, never a partial comment, if any field is invalid.
func RenderProgress(s ProgressState) (string, error) {
	if err := s.validate(); err != nil {
		return "", err
	}
	return StickyMarker + "\n" + progressMarkerLine(s) + "\n" +
		progressBlock(s) + "\n" + progressFootnote(s, "comment"), nil
}

// RenderProgressBody renders the same block with no hidden markers, for a
// check-run summary. Only the footnote's noun differs, since it is not a comment.
func RenderProgressBody(s ProgressState) (string, error) {
	if err := s.validate(); err != nil {
		return "", err
	}
	return progressBlock(s) + "\n" + progressFootnote(s, "check"), nil
}

// ComposeInterim puts the progress block above a finished static report, so its
// findings show before the agent review ends. The result has one StickyMarker,
// on line 1. Over MaxCommentBytes the report is cut, never the banner.
func ComposeInterim(s ProgressState, reportMarkdown string) (string, error) {
	head, err := RenderProgress(s)
	if err != nil {
		return "", err
	}
	report := strings.TrimSpace(strings.ReplaceAll(reportMarkdown, StickyMarker, ""))
	if report == "" {
		return head, nil
	}
	// "PR Gate: Passed" is the report's own heading. Under a review that is
	// still running it would read as the final result.
	const finalHeading = "### DevCouncil PR Gate: "
	if rest, ok := strings.CutPrefix(report, finalHeading); ok {
		report = "### Static checks only, not the final result: " + rest
	}
	return enforceCommentCap(head + "\n---\n\n" + interimNotice(s.Kind) + "\n\n" + report + "\n"), nil
}

func interimNotice(kind ProgressKind) string {
	const static = "The static checks below are finished, but they are not the final result"
	switch kind {
	case ProgressIncomplete:
		return "**" + static + ": the review did not finish.**"
	case ProgressSuperseded:
		return "**" + static + ": a newer commit replaced this run.**"
	default:
		return "**" + static + ": the review is still running.**"
	}
}

func progressBlock(s ProgressState) string {
	var b strings.Builder
	short := shortSHA(s.HeadSHA)
	switch s.Kind {
	case ProgressIncomplete:
		fmt.Fprintf(&b, "### DevCouncil did not finish reviewing `%s`\n\n", short)
		b.WriteString("This is not a pass. Push again or re-run the workflow to get a result.\n")
		if s.Current != "" {
			fmt.Fprintf(&b, "\nIt stopped during: %s.\n", progressStageLabel(s.Current))
		}
	case ProgressSuperseded:
		fmt.Fprintf(&b, "### DevCouncil stopped reviewing `%s`\n\n", short)
		b.WriteString("A newer commit replaced this run. This is not a pass; the result for the newer commit will appear here.\n")
	default:
		fmt.Fprintf(&b, "### DevCouncil is reviewing `%s`\n\n", short)
		if s.Style == ProgressAnimated {
			writeProgressPicture(&b, s.Current)
		}
		writeProgressChecklist(&b, s)
	}
	if s.RunURL != "" {
		fmt.Fprintf(&b, "\n[View the run](%s)\n", s.RunURL)
	}
	return b.String()
}

// writeProgressPicture embeds the light and dark drawings. The checklist says
// everything the picture shows, so nothing is lost if it does not load.
func writeProgressPicture(b *strings.Builder, current ProgressStage) {
	name, alt := "gate", "Animation: a pulse travels from the changed code out to the code that calls it"
	if current == StageAgent {
		name, alt = "agent", "Animation: reviewers read through the changed lines"
	}
	dark := progressImageBase + name + "-working-dark.svg"
	light := progressImageBase + name + "-working-light.svg"
	b.WriteString("<picture>\n")
	fmt.Fprintf(b, "  <source media=\"(prefers-color-scheme: dark)\" srcset=\"%s\">\n", dark)
	fmt.Fprintf(b, "  <source media=\"(prefers-color-scheme: light)\" srcset=\"%s\">\n", light)
	fmt.Fprintf(b, "  <img alt=\"%s\" src=\"%s\" width=\"720\">\n", alt, light)
	b.WriteString("</picture>\n\n")
}

func writeProgressChecklist(b *strings.Builder, s ProgressState) {
	current := slices.Index(s.Plan, s.Current)
	for i, stage := range s.Plan {
		label := progressStageLabel(stage)
		switch {
		case i < current:
			fmt.Fprintf(b, "- ✅ %s (done)\n", label)
		case i > current:
			fmt.Fprintf(b, "- ⬜ %s (waiting)\n", label)
		default:
			fmt.Fprintf(b, "- ⏳ **%s** (running)%s\n", label, agentProgressText(s))
		}
	}
}

func agentProgressText(s ProgressState) string {
	if s.Current != StageAgent {
		return ""
	}
	var parts []string
	if text := agentPhaseText(s.Agent.Phase); text != "" {
		parts = append(parts, text)
	}
	if s.Agent.ReviewersTotal > 0 {
		parts = append(parts, fmt.Sprintf("reviewer %d of %d done, %d finding(s) so far",
			s.Agent.ReviewersDone, s.Agent.ReviewersTotal, s.Agent.FindingsSoFar))
	}
	if len(parts) == 0 {
		return ""
	}
	return ": " + strings.Join(parts, "; ")
}

func progressFootnote(s ProgressState, noun string) string {
	if s.Kind != ProgressWorking {
		return ""
	}
	return "_This " + noun + " updates in place and is replaced by the result. If it still shows after an hour, the run was interrupted._\n"
}

// ParseProgressMarker reads the progress marker from line 2 of a comment whose
// line 1 is one of our markers. Anywhere else it is quoted text and is ignored.
// The caller must already know our bot wrote the comment.
func ParseProgressMarker(body string) (ProgressMarker, bool) {
	first, rest, ok := strings.Cut(body, "\n")
	if !ok || !ownMarkerLineRE().MatchString(strings.TrimSuffix(first, "\r")) {
		return ProgressMarker{}, false
	}
	second, _, _ := strings.Cut(rest, "\n")
	m := progressMarkerRE().FindStringSubmatch(strings.TrimSuffix(second, "\r"))
	if m == nil {
		return ProgressMarker{}, false
	}
	return ProgressMarker{Kind: ProgressKind(m[1]), HeadSHA: m[2], RunID: m[3]}, true
}

// ResultMarker says which run posted a result.
type ResultMarker struct {
	HeadSHA string
	RunID   string // "0" when the run was not known
}

// AppendResultMarker adds a last, hidden line to a final report, so that another
// run on the same commit can tell whose it is. The report is returned as it is if
// the marker would be invalid.
func AppendResultMarker(report, headSHA, runID string) string {
	if runID == "" {
		runID = progressNoRunID
	}
	line := fmt.Sprintf("<!-- devcouncil:pr-gate-result v1 head=%s run=%s -->", headSHA, runID)
	if !resultMarkerRE().MatchString(line) {
		return report
	}
	return strings.TrimRight(report, "\n") + "\n\n" + line + "\n"
}

// ParseResultMarker reads the result marker from the last line of a comment.
// Anywhere else it is quoted text. The caller must already know our bot wrote
// the comment.
func ParseResultMarker(body string) (ResultMarker, bool) {
	m := resultMarkerRE().FindStringSubmatch(resultMarkerLine(body))
	if m == nil {
		return ResultMarker{}, false
	}
	return ResultMarker{HeadSHA: m[1], RunID: m[2]}, true
}

// resultMarkerLine returns the last line of a comment if it is a result marker,
// and otherwise "".
func resultMarkerLine(body string) string {
	body = strings.TrimSpace(body)
	line := body[strings.LastIndexByte(body, '\n')+1:]
	if !resultMarkerRE().MatchString(line) {
		return ""
	}
	return line
}

// BuildRunURL assembles the link to a workflow run. It returns "" unless every
// part is valid, because a progress comment is still useful with no link.
func BuildRunURL(serverURL, repository, runID string) string {
	base, err := validateHTTPSOrLoopbackURL(serverURL, "server URL")
	if err != nil {
		return ""
	}
	parsed, err := url.Parse(base)
	if err != nil || parsed.Path != "" || parsed.RawQuery != "" {
		return ""
	}
	owner, repo, err := SplitRepository(repository)
	if err != nil {
		return ""
	}
	runURL := base + "/" + owner + "/" + repo + "/actions/runs/" + runID
	if !progressRunURLRE().MatchString(runURL) {
		return ""
	}
	return runURL
}
