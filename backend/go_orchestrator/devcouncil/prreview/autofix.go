package prreview

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/llm"
	"github.com/bharathvbcr/DevCouncil/backend/llm/bedrock"
	"github.com/bharathvbcr/DevCouncil/backend/llm/budget"
)

const (
	// DefaultAutoFixMaxIterations bounds the patch-generation + re-verification loop.
	DefaultAutoFixMaxIterations = 2
	// HardMaxAutoFixIterations is the absolute ceiling on auto-fix iterations.
	HardMaxAutoFixIterations = 3
)

// ErrForkAutoFixRefused is returned whenever auto-fix is requested for a fork PR.
var ErrForkAutoFixRefused = errors.New("prreview: auto-fix commits are strictly refused on fork pull requests")

// ErrAutoFixDisabled is returned when auto-fix is invoked without explicit opt-in.
var ErrAutoFixDisabled = errors.New("prreview: auto-fix is opt-in and not enabled")

// FileEdit describes one targeted text replacement inside a repository file.
type FileEdit struct {
	Path    string `json:"path"`
	OldText string `json:"old_text"`
	NewText string `json:"new_text"`
}

// AutoFixPatch is a candidate patch proposed by the metered LLM for deterministic
// re-verification with dcverify and devmap.
type AutoFixPatch struct {
	CommitMessage string     `json:"commit_message"`
	Edits         []FileEdit `json:"edits"`
}

// AutoFixConfig configures the bounded opt-in auto-fix verification loop.
// Autonomous pull request merging is strictly prohibited and unsupported.
type AutoFixConfig struct {
	Enabled          bool
	MaxIterations    int
	Model            string
	Provider         llm.Provider
	Bedrock          bedrock.Config
	BudgetLedger     *budget.Ledger
	BudgetLedgerPath string
	BudgetCapNanoUSD int64
	Scrubber         *redact.Scrubber
	// ApplyPatch applies a proposed patch inside repoDir (defaults to safe in-repo replacement).
	ApplyPatch func(ctx context.Context, repoDir string, patch AutoFixPatch) error
	// VerifyRigor deterministically verifies the patched tree with dcverify.
	VerifyRigor func(ctx context.Context, repoDir string) (passed bool, detail string, err error)
	// VerifyBlast deterministically re-indexes and evaluates blast radius with devmap.
	VerifyBlast func(ctx context.Context, repoDir string) (*devmap.Blast, error)
}

// AutoFixRequest describes the findings and workspace for an opt-in auto-fix attempt.
type AutoFixRequest struct {
	TaskID   string
	RepoDir  string
	IsFork   bool
	Findings []dc.ReviewFinding
	Context  SlicedContext
}

// AutoFixResult records the outcome of the bounded auto-fix verification loop.
type AutoFixResult struct {
	Verified     bool          `json:"verified"`
	Iterations   int           `json:"iterations"`
	Patch        AutoFixPatch  `json:"patch"`
	RigorPassed  bool          `json:"rigor_passed"`
	DevMapPassed bool          `json:"devmap_passed"`
	Blast        *devmap.Blast `json:"blast,omitempty"`
	LastFailure  string        `json:"last_failure,omitempty"`
}

// RunAutoFixLoop runs a bounded patch-generation and deterministic re-verification
// loop for opt-in auto-fix commits. Every candidate patch MUST pass both dcverify
// (VerifyRigor) and devmap (VerifyBlast) before Verified is returned true.
func RunAutoFixLoop(ctx context.Context, cfg AutoFixConfig, req AutoFixRequest) (*AutoFixResult, error) {
	if !cfg.Enabled {
		return nil, ErrAutoFixDisabled
	}
	if req.IsFork {
		return nil, ErrForkAutoFixRefused
	}
	if strings.TrimSpace(req.RepoDir) == "" {
		return nil, errors.New("prreview: auto-fix repo_dir is required")
	}
	if cfg.VerifyRigor == nil || cfg.VerifyBlast == nil {
		return nil, errors.New("prreview: auto-fix requires both dcverify (VerifyRigor) and devmap (VerifyBlast) verifiers")
	}
	if len(req.Findings) == 0 {
		return &AutoFixResult{Verified: false, LastFailure: "no findings to fix"}, nil
	}

	maxIter := cfg.MaxIterations
	if maxIter <= 0 {
		maxIter = DefaultAutoFixMaxIterations
	}
	if maxIter > HardMaxAutoFixIterations {
		maxIter = HardMaxAutoFixIterations
	}

	ledger := cfg.BudgetLedger
	if ledger == nil {
		if strings.TrimSpace(cfg.BudgetLedgerPath) == "" || cfg.BudgetCapNanoUSD <= 0 {
			return nil, errors.New("prreview: auto-fix requires a budget ledger and positive spend cap")
		}
		var err error
		ledger, err = budget.Open(ctx, cfg.BudgetLedgerPath, cfg.BudgetCapNanoUSD)
		if err != nil {
			return nil, fmt.Errorf("prreview: open auto-fix budget ledger: %w", err)
		}
	}

	baseProvider := cfg.Provider
	if baseProvider == nil {
		bcfg := cfg.Bedrock
		if strings.TrimSpace(bcfg.ServiceTier) == "" {
			bcfg.ServiceTier = bedrock.ServiceTierFlex
		}
		baseProvider = bedrock.New(bcfg, nil)
	}
	metered := &budget.Provider{
		Inner:  baseProvider,
		Ledger: ledger,
		TaskID: req.TaskID,
	}

	applyFn := cfg.ApplyPatch
	if applyFn == nil {
		applyFn = defaultApplyPatch
	}

	model := strings.TrimSpace(cfg.Model)
	if model == "" {
		model = bedrock.DefaultModel
	}

	var feedback string
	res := &AutoFixResult{}

	for iter := 1; iter <= maxIter; iter++ {
		res.Iterations = iter
		prompt := buildAutoFixPrompt(req.Findings, req.Context, feedback)
		// Scrub the fully assembled prompt before it leaves the process; fail
		// closed (no provider call) when scrubbing fails.
		if cfg.Scrubber != nil {
			scrubbed, err := cfg.Scrubber.Scrub(ctx, prompt)
			if err != nil {
				return nil, fmt.Errorf("prreview: redact auto-fix prompt: %w", err)
			}
			prompt = scrubbed
		}
		raw, err := invokeProviderText(ctx, metered, llm.Request{
			Model: model,
			System: "You generate minimal, surgical code fixes for verified PR review findings. " +
				"Respond ONLY with JSON: {\"commit_message\":\"...\",\"edits\":[{\"path\":\"...\",\"old_text\":\"...\",\"new_text\":\"...\"}]}",
			MaxTokens: 2048,
			Messages: []llm.Message{
				{Role: llm.RoleUser, Content: llm.Content{llm.TextBlock{Text: prompt}}},
			},
		})
		if err != nil {
			res.LastFailure = err.Error()
			if errors.Is(err, budget.ErrExhausted) {
				return res, err
			}
			feedback = "LLM patch generation failed: " + err.Error()
			continue
		}

		patch, err := parseAutoFixPatch(raw)
		if err != nil || len(patch.Edits) == 0 {
			res.LastFailure = "invalid or empty patch response"
			feedback = "Previous response was not valid JSON with non-empty edits."
			continue
		}
		if strings.TrimSpace(patch.CommitMessage) == "" {
			patch.CommitMessage = "fix: apply verified DevCouncil auto-fix"
		}
		if cfg.Scrubber != nil {
			scrubbedMsg, err := cfg.Scrubber.Scrub(ctx, patch.CommitMessage)
			if err != nil {
				return nil, fmt.Errorf("prreview: redact auto-fix commit message: %w", err)
			}
			patch.CommitMessage = scrubbedMsg
		}

		// Every attempt is applied to, and judged against, the original
		// checkout: a failed or rejected attempt is rolled back before the
		// next one, so the returned patch reproduces the verified tree.
		snap, err := snapshotEditTargets(req.RepoDir, patch)
		if err != nil {
			res.LastFailure = fmt.Sprintf("apply patch: %v", err)
			feedback = "Patch failed to apply cleanly: " + err.Error()
			continue
		}

		if err := applyFn(ctx, req.RepoDir, patch); err != nil {
			res.LastFailure = fmt.Sprintf("apply patch: %v", err)
			feedback = "Patch failed to apply cleanly: " + err.Error()
			if rerr := snap.restore(); rerr != nil {
				return res, fmt.Errorf("prreview: roll back failed auto-fix attempt: %w", rerr)
			}
			continue
		}

		rigorOK, rigorDetail, rigorErr := cfg.VerifyRigor(ctx, req.RepoDir)
		if rigorErr != nil || !rigorOK {
			res.RigorPassed = false
			res.LastFailure = fmt.Sprintf("dcverify failed: %s (%v)", rigorDetail, rigorErr)
			feedback = "dcverify rejected the patch: " + res.LastFailure
			if rerr := snap.restore(); rerr != nil {
				return res, fmt.Errorf("prreview: roll back rejected auto-fix attempt: %w", rerr)
			}
			continue
		}
		res.RigorPassed = true

		blast, blastErr := cfg.VerifyBlast(ctx, req.RepoDir)
		if blastErr != nil || blast == nil {
			res.DevMapPassed = false
			res.LastFailure = fmt.Sprintf("devmap verification failed: %v", blastErr)
			feedback = "devmap rejected the patch: " + res.LastFailure
			if rerr := snap.restore(); rerr != nil {
				return res, fmt.Errorf("prreview: roll back rejected auto-fix attempt: %w", rerr)
			}
			continue
		}
		res.DevMapPassed = true
		res.Blast = blast
		res.Patch = patch
		res.Verified = true
		res.LastFailure = ""
		return res, nil
	}

	return res, nil
}

func buildAutoFixPrompt(findings []dc.ReviewFinding, sliced SlicedContext, feedback string) string {
	var b strings.Builder
	b.WriteString("Findings to fix:\n")
	for _, f := range findings {
		fmt.Fprintf(&b, "- [%s] (%s) %s\n", f.Severity, f.Location, f.Summary)
	}
	if sliced.PromptText != "" {
		b.WriteString("\nCode context:\n")
		b.WriteString(sliced.PromptText)
		b.WriteByte('\n')
	}
	if feedback != "" {
		b.WriteString("\nPrevious verification feedback:\n")
		b.WriteString(feedback)
		b.WriteByte('\n')
		b.WriteString("The previous attempt was rolled back: write every edit against the original code.\n")
	}
	return b.String()
}

func parseAutoFixPatch(raw string) (AutoFixPatch, error) {
	s := strings.TrimSpace(raw)
	if idx := strings.Index(s, "{"); idx >= 0 {
		if end := strings.LastIndex(s, "}"); end > idx {
			s = s[idx : end+1]
		}
	}
	var p AutoFixPatch
	if err := json.Unmarshal([]byte(s), &p); err != nil {
		return AutoFixPatch{}, err
	}
	return p, nil
}

// editTarget resolves an edit path inside absRoot, refusing unsafe paths.
func editTarget(absRoot, path string) (rel, full string, err error) {
	rel = filepath.Clean(strings.TrimSpace(path))
	if rel == "" || rel == "." || filepath.IsAbs(rel) || strings.HasPrefix(rel, "..") {
		return "", "", fmt.Errorf("refusing unsafe edit path %q", path)
	}
	full = filepath.Join(absRoot, rel)
	if !strings.HasPrefix(full, absRoot+string(os.PathSeparator)) {
		return "", "", fmt.Errorf("refusing path escape %q", path)
	}
	return rel, full, nil
}

// editSnapshot holds the pre-attempt contents of every file a patch names.
type editSnapshot struct {
	files   map[string][]byte
	missing map[string]bool
}

// snapshotEditTargets records the current contents of every file patch edits.
// Unsafe paths are skipped: the default applier refuses them before writing.
func snapshotEditTargets(repoDir string, patch AutoFixPatch) (*editSnapshot, error) {
	absRoot, err := filepath.Abs(repoDir)
	if err != nil {
		return nil, err
	}
	snap := &editSnapshot{files: make(map[string][]byte), missing: make(map[string]bool)}
	for _, e := range patch.Edits {
		_, full, err := editTarget(absRoot, e.Path)
		if err != nil {
			continue
		}
		if _, seen := snap.files[full]; seen || snap.missing[full] {
			continue
		}
		data, err := os.ReadFile(full)
		switch {
		case err == nil:
			snap.files[full] = data
		case errors.Is(err, os.ErrNotExist):
			snap.missing[full] = true
		default:
			return nil, err
		}
	}
	return snap, nil
}

// restore puts every snapshotted file back as it was before the attempt.
func (s *editSnapshot) restore() error {
	for full, data := range s.files {
		if err := os.WriteFile(full, data, 0o644); err != nil {
			return err
		}
	}
	for full := range s.missing {
		if err := os.Remove(full); err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
	}
	return nil
}

func defaultApplyPatch(_ context.Context, repoDir string, patch AutoFixPatch) error {
	absRoot, err := filepath.Abs(repoDir)
	if err != nil {
		return err
	}
	for _, e := range patch.Edits {
		rel, full, err := editTarget(absRoot, e.Path)
		if err != nil {
			return err
		}
		data, err := os.ReadFile(full)
		if err != nil {
			return err
		}
		content := string(data)
		if !strings.Contains(content, e.OldText) {
			return fmt.Errorf("target text not found in %s", rel)
		}
		updated := strings.Replace(content, e.OldText, e.NewText, 1)
		if err := os.WriteFile(full, []byte(updated), 0o644); err != nil {
			return err
		}
	}
	return nil
}
