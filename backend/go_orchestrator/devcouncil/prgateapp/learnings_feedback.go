package prgateapp

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// LearningProposal describes a proposed versioned update to
// `.devcouncil/review_learnings.yaml` targeting a non-default review branch
// so human maintainers always review learning updates before merge.
type LearningProposal struct {
	Owner         string               `json:"owner"`
	Repo          string               `json:"repo"`
	BaseBranch    string               `json:"base_branch"`
	BranchName    string               `json:"branch_name"`
	FilePath      string               `json:"file_path"`
	Content       []byte               `json:"-"`
	ContentSHA256 string               `json:"content_sha256"`
	ExistingSHA   string               `json:"existing_sha,omitempty"`
	PullNumber    int                  `json:"pull_number"`
	Entry         prgate.LearningEntry `json:"entry"`
	Title         string               `json:"title"`
	Body          string               `json:"body"`
}

// LearningsProposer reads the existing `.devcouncil/review_learnings.yaml` file
// and opens or updates a pull request on a dedicated branch (never committing
// directly to the repository's protected default branch).
type LearningsProposer interface {
	ReadLearningsFile(ctx context.Context, owner, repo, ref, filePath string) (content []byte, blobSHA string, err error)
	ProposeLearningsPR(ctx context.Context, proposal LearningProposal) error
}

// IsAuthorizedFeedbackAuthor reports whether a GitHub `author_association`
// value grants repository maintainer/write authorization for updating learnings.
func IsAuthorizedFeedbackAuthor(assoc string) bool {
	switch strings.ToUpper(strings.TrimSpace(assoc)) {
	case "OWNER", "MEMBER", "COLLABORATOR":
		return true
	default:
		return false
	}
}

func isBotUser(u FeedbackUser) bool {
	return strings.EqualFold(strings.TrimSpace(u.Type), "Bot") ||
		strings.HasSuffix(strings.ToLower(strings.TrimSpace(u.Login)), "[bot]")
}

// ExtractLearningCandidate parses an explicit learning or dismissal directive
// from a PR review comment, PR review dismissal, or PR issue comment.
func ExtractLearningCandidate(eventType, action, body, filePath, authorRole string, pullNumber int) (prgate.LearningEntry, bool) {
	raw := strings.TrimSpace(body)
	if raw == "" {
		return prgate.LearningEntry{}, false
	}

	var ruleText string
	actionMode := "suppress"

	// Scan line by line for explicit slash commands or dismissal prefixes.
	for _, line := range strings.Split(raw, "\n") {
		trimmed := strings.TrimSpace(line)
		lower := strings.ToLower(trimmed)
		switch {
		case strings.HasPrefix(lower, "/devcouncil learn "):
			ruleText = strings.TrimSpace(trimmed[len("/devcouncil learn "):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "/devcouncil suppress "):
			ruleText = strings.TrimSpace(trimmed[len("/devcouncil suppress "):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "/devcouncil ignore "):
			ruleText = strings.TrimSpace(trimmed[len("/devcouncil ignore "):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "/stitch learn "):
			ruleText = strings.TrimSpace(trimmed[len("/stitch learn "):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "/stitch suppress "):
			ruleText = strings.TrimSpace(trimmed[len("/stitch suppress "):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "false positive:"):
			ruleText = strings.TrimSpace(trimmed[len("false positive:"):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "dismiss:"):
			ruleText = strings.TrimSpace(trimmed[len("dismiss:"):])
			actionMode = "suppress"
		case strings.HasPrefix(lower, "ignore:"):
			ruleText = strings.TrimSpace(trimmed[len("ignore:"):])
			actionMode = "suppress"
		}
		if ruleText != "" {
			break
		}
	}

	// A dismissed review with a non-empty explanation body is treated as a dismissal learning.
	if ruleText == "" && eventType == "pull_request_review" && strings.EqualFold(strings.TrimSpace(action), "dismissed") {
		ruleText = raw
	}

	if ruleText == "" {
		return prgate.LearningEntry{}, false
	}

	category := "review"
	if strings.HasPrefix(strings.ToLower(ruleText), "category=") {
		parts := strings.SplitN(ruleText, " ", 2)
		catVal := strings.TrimPrefix(strings.ToLower(parts[0]), "category=")
		if catVal != "" && len(parts) == 2 {
			category = catVal
			ruleText = strings.TrimSpace(parts[1])
		}
	}
	if ruleText == "" {
		return prgate.LearningEntry{}, false
	}

	scope := normalizeFeedbackScope(filePath)
	return prgate.LearningEntry{
		Scope:       scope,
		Category:    category,
		Rule:        ruleText,
		Action:      actionMode,
		SourcePR:    pullNumber,
		SourceEvent: eventType,
		AuthorRole:  strings.ToUpper(strings.TrimSpace(authorRole)),
	}, true
}

func normalizeFeedbackScope(p string) string {
	s := strings.TrimSpace(strings.ReplaceAll(p, "\\", "/"))
	if s == "" {
		return ""
	}
	s = strings.TrimLeft(s, "/")
	cleaned := path.Clean(s)
	if cleaned == "." || cleaned == "/" || cleaned == ".." || strings.HasPrefix(cleaned, "../") {
		return ""
	}
	return cleaned
}

type feedbackWebhookInput struct {
	deliveryID      string
	eventType       string
	action          string
	body            string
	filePath        string
	authorAssoc     string
	author          FeedbackUser
	sender          FeedbackUser
	pullNumber      int
	crossRepository bool
	baseBranch      string
	repository      RepositoryBody
	installation    InstallationRef
}

func (s *Server) handleFeedbackWebhook(w http.ResponseWriter, r *http.Request, fb feedbackWebhookInput) {
	owner, repoName, ok := splitOwnerRepo(fb.repository.FullName)
	if !ok {
		owner = strings.TrimSpace(fb.repository.Owner.Login)
		repoName = strings.TrimSpace(fb.repository.Name)
	}
	if owner == "" || repoName == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if fb.installation.ID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}

	// Reject bot accounts and unauthorized roles fail-closed.
	if isBotUser(fb.author) || isBotUser(fb.sender) {
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_bot"})
		return
	}
	if !IsAuthorizedFeedbackAuthor(fb.authorAssoc) {
		writeJSON(w, http.StatusForbidden, map[string]string{"error": "unauthorized_feedback_author"})
		return
	}
	// Reject cross-repository fork PRs so untrusted fork contexts cannot mutate learnings.
	if fb.crossRepository {
		writeJSON(w, http.StatusForbidden, map[string]string{"error": "fork_pr_rejected"})
		return
	}

	candidate, hasDirective := ExtractLearningCandidate(fb.eventType, fb.action, fb.body, fb.filePath, fb.authorAssoc, fb.pullNumber)
	if !hasDirective {
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_no_learning_directive"})
		return
	}
	if prgate.IsHardSafetyLearning(candidate) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "hard_safety_gate_protected"})
		return
	}

	// Replay protection before rate limit and dcredact invocation.
	if s.deliveries.SeenOrRecord(fb.deliveryID) {
		w.Header().Set("X-DevCouncil-Duplicate", "true")
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "duplicate_ignored",
			"duplicate":   true,
			"delivery_id": fb.deliveryID,
		})
		return
	}

	rateKey := fmt.Sprintf("%d:%s/%s", fb.installation.ID, owner, repoName)
	if !s.limiter.Allow(rateKey) {
		s.deliveries.Remove(fb.deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	ctx, cancel := context.WithTimeout(r.Context(), 15*time.Second)
	defer cancel()

	// Fail closed: candidate learning text MUST be scrubbed via dcredact
	// (`ok: true`, `redaction_ran: true`) before writing or proposing updates.
	scrubbedEntry, err := scrubLearningCandidate(ctx, s.cfg.Scrubber, candidate)
	if err != nil {
		s.deliveries.Remove(fb.deliveryID)
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "redaction_failed"})
		return
	}
	// Re-check hard-safety after redaction in case obfuscated tokens decoded.
	if prgate.IsHardSafetyLearning(scrubbedEntry) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "hard_safety_gate_protected"})
		return
	}

	if s.cfg.LearningsProposer == nil {
		s.deliveries.Remove(fb.deliveryID)
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "learnings_proposer_unconfigured"})
		return
	}

	baseBranch := strings.TrimSpace(fb.baseBranch)
	if baseBranch == "" {
		baseBranch = strings.TrimSpace(fb.repository.DefaultBranch)
	}
	if baseBranch == "" {
		baseBranch = "main"
	}

	proposal, err := buildLearningProposal(ctx, s.cfg.LearningsProposer, owner, repoName, baseBranch, fb.pullNumber, scrubbedEntry)
	if err != nil {
		s.deliveries.Remove(fb.deliveryID)
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "learnings_proposal_failed"})
		return
	}
	if proposal.BranchName == "" || proposal.BranchName == proposal.BaseBranch {
		s.deliveries.Remove(fb.deliveryID)
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "direct_default_branch_write_forbidden"})
		return
	}
	if err := s.cfg.LearningsProposer.ProposeLearningsPR(ctx, proposal); err != nil {
		s.deliveries.Remove(fb.deliveryID)
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "learnings_proposal_failed"})
		return
	}

	writeJSON(w, http.StatusAccepted, map[string]any{
		"status":         "learning_proposed",
		"delivery_id":    fb.deliveryID,
		"learning_id":    proposal.Entry.ID,
		"branch":         proposal.BranchName,
		"content_sha256": proposal.ContentSHA256,
	})
}

// scrubLearningCandidate enforces fail-closed dcredact redaction on candidate
// learning text. It refuses to proceed if no dcredact binary is configured or
// if dcredact returns an error or `redaction_ran: false`.
func scrubLearningCandidate(ctx context.Context, scrubber *redact.Scrubber, entry prgate.LearningEntry) (prgate.LearningEntry, error) {
	if scrubber == nil || scrubber.Client == nil {
		return prgate.LearningEntry{}, redact.ErrNoBinary
	}
	strictScrubber := &redact.Scrubber{
		Client:        scrubber.Client,
		RequireBinary: true,
	}
	scrubbedRule, err := strictScrubber.Scrub(ctx, entry.Rule)
	if err != nil {
		return prgate.LearningEntry{}, err
	}
	entry.Rule = strings.TrimSpace(scrubbedRule)
	if entry.Rule == "" {
		return prgate.LearningEntry{}, errors.New("scrubbed learning rule is empty")
	}
	if entry.Scope != "" {
		scrubbedScope, err := strictScrubber.Scrub(ctx, entry.Scope)
		if err != nil {
			return prgate.LearningEntry{}, err
		}
		entry.Scope = normalizeFeedbackScope(scrubbedScope)
	}
	entry.ID = prgate.LearningID(entry.Scope, entry.Category, entry.Rule)
	return entry, nil
}

func buildLearningProposal(
	ctx context.Context,
	proposer LearningsProposer,
	owner, repo, baseBranch string,
	pullNumber int,
	entry prgate.LearningEntry,
) (LearningProposal, error) {
	existingBytes, existingSHA, err := proposer.ReadLearningsFile(ctx, owner, repo, baseBranch, prgate.DefaultLearningsPath)
	var lf *prgate.LearningsFile
	switch {
	case err == nil:
		lf, err = prgate.ParseLearnings(existingBytes)
		if err != nil {
			return LearningProposal{}, fmt.Errorf("parse existing learnings: %w", err)
		}
	case errors.Is(err, os.ErrNotExist):
		lf = &prgate.LearningsFile{
			Version:   prgate.LearningsSchemaVersion,
			Learnings: []prgate.LearningEntry{},
		}
	default:
		return LearningProposal{}, fmt.Errorf("read existing learnings: %w", err)
	}

	// Upsert by deterministic ID so repeated feedback is idempotent.
	replaced := false
	for i := range lf.Learnings {
		if lf.Learnings[i].ID == entry.ID {
			lf.Learnings[i] = entry
			replaced = true
			break
		}
	}
	if !replaced {
		if len(lf.Learnings) >= prgate.MaxLearningsEntries {
			return LearningProposal{}, fmt.Errorf("learnings cap (%d) reached", prgate.MaxLearningsEntries)
		}
		lf.Learnings = append(lf.Learnings, entry)
	}

	outYAML, err := prgate.MarshalLearningsYAML(lf)
	if err != nil {
		return LearningProposal{}, err
	}

	branchName := fmt.Sprintf("devcouncil/learnings-pr-%d", pullNumber)
	if pullNumber <= 0 {
		branchName = "devcouncil/learnings-" + entry.ID
	}

	return LearningProposal{
		Owner:         owner,
		Repo:          repo,
		BaseBranch:    baseBranch,
		BranchName:    branchName,
		FilePath:      prgate.DefaultLearningsPath,
		Content:       outYAML,
		ContentSHA256: prgate.LearningsDigest(outYAML),
		ExistingSHA:   existingSHA,
		PullNumber:    pullNumber,
		Entry:         entry,
		Title:         fmt.Sprintf("chore(devcouncil): update review learnings from PR #%d", pullNumber),
		Body:          fmt.Sprintf("Proposed redacted update to `%s` captured from verified maintainer feedback on PR #%d (`%s`).", prgate.DefaultLearningsPath, pullNumber, entry.ID),
	}, nil
}
