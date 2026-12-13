package prgateapp

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const maxDedupSiblingPRs = 50

// DedupFileOverlap records a file touched by both the subject PR(s) and an open sibling PR.
type DedupFileOverlap struct {
	Path      string
	SubjectPR int
	SiblingPR int
}

// DedupPatchDuplicate records a patch-ID duplicate between a subject PR and an open sibling PR.
type DedupPatchDuplicate struct {
	PatchID   string
	SubjectPR int
	SiblingPR int
}

// DedupReport summarizes pre-CI file-overlap and patch-ID deduplication findings.
type DedupReport struct {
	BaseRef       string
	CheckedPRs    int
	Overlaps      []DedupFileOverlap
	Duplicates    []DedupPatchDuplicate
	DegradedError string
}

// ComputeCanonicalPatchID computes a deterministic SHA-256 patch identifier
// over a PR's changed files and normalized diff hunks (stripping hunk line
// numbers and whitespace, matching the intent of `git patch-id --stable`).
func ComputeCanonicalPatchID(files []PullRequestFile) string {
	if len(files) == 0 {
		return ""
	}
	sorted := make([]PullRequestFile, len(files))
	copy(sorted, files)
	sort.Slice(sorted, func(i, j int) bool {
		return sorted[i].Filename < sorted[j].Filename
	})

	h := sha256.New()
	wrote := false
	for _, f := range sorted {
		patch := strings.TrimSpace(f.Patch)
		if patch == "" {
			continue
		}
		wrote = true
		_, _ = h.Write([]byte("file:"))
		_, _ = h.Write([]byte(strings.TrimSpace(f.Filename)))
		_, _ = h.Write([]byte("\n"))
		for _, line := range strings.Split(patch, "\n") {
			if strings.HasPrefix(line, "@@") {
				continue
			}
			// Normalize whitespace within diff lines for stable patch-ID matching.
			norm := stripWhitespace(line)
			if norm == "" {
				continue
			}
			_, _ = h.Write([]byte(norm))
			_, _ = h.Write([]byte("\n"))
		}
	}
	if !wrote {
		return ""
	}
	return hex.EncodeToString(h.Sum(nil))
}

func stripWhitespace(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c != ' ' && c != '\t' && c != '\r' {
			b.WriteByte(c)
		}
	}
	return b.String()
}

// runPreCIDedup inspects open pull requests targeting baseRef for file overlaps
// and patch-ID duplicates against subjectPRNumbers and returns a completed
// `devcouncil/pr-dedup` CheckRunRequest.
func (s *Server) runPreCIDedup(
	ctx context.Context,
	token, owner, repo, headSHA, baseRef string,
	subjectPRNumbers []int,
) CheckRunRequest {
	baseRef = normalizeBranchRef(baseRef)
	openPRs, err := s.cfg.GitHub.ListOpenPullRequests(ctx, token, owner, repo, baseRef)
	if err != nil {
		return buildDedupCheckRun(headSHA, DedupReport{
			BaseRef:       baseRef,
			DegradedError: fmt.Sprintf("could not list open pull requests for pre-CI deduplication: %v", err),
		})
	}

	subjectSet := make(map[int]bool, len(subjectPRNumbers))
	for _, n := range subjectPRNumbers {
		if n > 0 {
			subjectSet[n] = true
		}
	}

	// Collect files and canonical patch-IDs for subject PR(s).
	type prFingerprint struct {
		number  int
		files   map[string]bool
		patchID string
	}
	var subjects []prFingerprint
	for _, n := range subjectPRNumbers {
		if n <= 0 {
			continue
		}
		files, fErr := s.cfg.GitHub.ListPullRequestFiles(ctx, token, owner, repo, n)
		if fErr != nil {
			return buildDedupCheckRun(headSHA, DedupReport{
				BaseRef:       baseRef,
				DegradedError: fmt.Sprintf("could not inspect files for PR #%d: %v", n, fErr),
			})
		}
		fileSet := make(map[string]bool, len(files))
		for _, f := range files {
			if f.Filename != "" {
				fileSet[f.Filename] = true
			}
		}
		subjects = append(subjects, prFingerprint{
			number:  n,
			files:   fileSet,
			patchID: ComputeCanonicalPatchID(files),
		})
	}

	// Compare subject PRs against open sibling PRs targeting the same base branch.
	var report DedupReport
	report.BaseRef = baseRef
	siblingsChecked := 0
	for _, pr := range openPRs {
		if pr.Number <= 0 || subjectSet[pr.Number] {
			continue
		}
		if baseRef != "" && pr.Base.Ref != "" && normalizeBranchRef(pr.Base.Ref) != baseRef {
			continue
		}
		if siblingsChecked >= maxDedupSiblingPRs {
			break
		}
		siblingsChecked++
		files, fErr := s.cfg.GitHub.ListPullRequestFiles(ctx, token, owner, repo, pr.Number)
		if fErr != nil {
			return buildDedupCheckRun(headSHA, DedupReport{
				BaseRef:       baseRef,
				CheckedPRs:    siblingsChecked,
				DegradedError: fmt.Sprintf("could not inspect files for sibling PR #%d: %v", pr.Number, fErr),
			})
		}
		sibFiles := make(map[string]bool, len(files))
		for _, f := range files {
			if f.Filename != "" {
				sibFiles[f.Filename] = true
			}
		}
		sibPatchID := ComputeCanonicalPatchID(files)

		for _, subj := range subjects {
			if subj.patchID != "" && sibPatchID != "" && subj.patchID == sibPatchID {
				report.Duplicates = append(report.Duplicates, DedupPatchDuplicate{
					PatchID:   subj.patchID,
					SubjectPR: subj.number,
					SiblingPR: pr.Number,
				})
			}
			for path := range subj.files {
				if sibFiles[path] {
					report.Overlaps = append(report.Overlaps, DedupFileOverlap{
						Path:      path,
						SubjectPR: subj.number,
						SiblingPR: pr.Number,
					})
				}
			}
		}
	}
	report.CheckedPRs = siblingsChecked

	sort.Slice(report.Duplicates, func(i, j int) bool {
		if report.Duplicates[i].SubjectPR != report.Duplicates[j].SubjectPR {
			return report.Duplicates[i].SubjectPR < report.Duplicates[j].SubjectPR
		}
		return report.Duplicates[i].SiblingPR < report.Duplicates[j].SiblingPR
	})
	sort.Slice(report.Overlaps, func(i, j int) bool {
		if report.Overlaps[i].Path != report.Overlaps[j].Path {
			return report.Overlaps[i].Path < report.Overlaps[j].Path
		}
		if report.Overlaps[i].SubjectPR != report.Overlaps[j].SubjectPR {
			return report.Overlaps[i].SubjectPR < report.Overlaps[j].SubjectPR
		}
		return report.Overlaps[i].SiblingPR < report.Overlaps[j].SiblingPR
	})

	return buildDedupCheckRun(headSHA, report)
}

func buildDedupCheckRun(headSHA string, report DedupReport) CheckRunRequest {
	if report.DegradedError != "" {
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure", // fail closed, never neutral
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Dedup: inspection degraded (failing closed)",
				Summary: sanitizeAnnotationText(report.DegradedError),
			},
		}
	}

	if len(report.Duplicates) == 0 && len(report.Overlaps) == 0 {
		baseNote := "the target base branch"
		if report.BaseRef != "" {
			baseNote = "`" + sanitizeCode(report.BaseRef) + "`"
		}
		return CheckRunRequest{
			Name:       DedupCheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "success",
			Output: CheckRunOutput{
				Title:   fmt.Sprintf("DevCouncil PR Dedup: clean (%d sibling PR(s) checked)", report.CheckedPRs),
				Summary: fmt.Sprintf("No patch-ID duplicates or file overlaps detected across %d open sibling pull request(s) targeting %s.", report.CheckedPRs, baseNote),
			},
		}
	}

	var b strings.Builder
	b.WriteString("### Pre-CI Cross-PR Collision & Duplicate Report\n\n")
	if len(report.Duplicates) > 0 {
		b.WriteString("#### Patch-ID Duplicates\n\n")
		for _, dup := range report.Duplicates {
			shortID := dup.PatchID
			if len(shortID) > 12 {
				shortID = shortID[:12]
			}
			fmt.Fprintf(&b, "- PR #%d duplicates open PR #%d (canonical patch-ID `%s`)\n", dup.SubjectPR, dup.SiblingPR, shortID)
		}
		b.WriteString("\n")
	}
	if len(report.Overlaps) > 0 {
		b.WriteString("#### File Overlaps\n\n")
		for _, ov := range report.Overlaps {
			fmt.Fprintf(&b, "- `%s` overlaps between PR #%d and open sibling PR #%d\n", ov.Path, ov.SubjectPR, ov.SiblingPR)
		}
	}

	var annotations []CheckRunAnnotation
	for _, ov := range report.Overlaps {
		if len(annotations) >= MaxCheckRunAnnotations {
			break
		}
		if err := gitrev.CheckRepoPath(ov.Path); err != nil {
			continue
		}
		annotations = append(annotations, CheckRunAnnotation{
			Path:            ov.Path,
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "failure",
			Title:           "devcouncil/pr-dedup/file-overlap",
			Message:         fmt.Sprintf("File overlaps with open sibling PR #%d", ov.SiblingPR),
		})
	}

	return CheckRunRequest{
		Name:       DedupCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:       fmt.Sprintf("DevCouncil PR Dedup: %d duplicate(s), %d file overlap(s)", len(report.Duplicates), len(report.Overlaps)),
			Summary:     b.String(),
			Annotations: annotations,
		},
	}
}
