package main

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
)

const (
	CorpusSchemaVersion = "devcouncil.prgate_corpus/v1"
	MinCorpusEntries    = 100
	MinCorpusRepos      = 3
)

// CorpusManifest is the versioned, committed evaluation corpus of labeled real PRs.
type CorpusManifest struct {
	Schema           string        `json:"schema"`
	Version          string        `json:"version"`
	GeneratedAt      string        `json:"generated_at"`
	LabelingCriteria string        `json:"labeling_criteria"`
	Entries          []CorpusEntry `json:"entries"`
}

// CorpusEntry is one labeled pull request / commit range in a public repository.
type CorpusEntry struct {
	ID             string `json:"id"`
	Repo           string `json:"repo"`
	RepoURL        string `json:"repo_url"`
	Language       string `json:"language"`
	PRNumber       int    `json:"pr_number,omitempty"`
	BaseSHA        string `json:"base_sha"`
	HeadSHA        string `json:"head_sha"`
	DefectLabel    string `json:"defect_label"`    // "clean" | "defective"
	DefectCategory string `json:"defect_category"` // "none" | "post_merge_bug_fix" | "ci_regression" | "reverted_change" | "test_defect" | "security_defect" | "broken_caller" | "stub_or_placeholder"
	CIPassStatus   string `json:"ci_pass_status"`  // "passed" | "failed"
	EvidenceRef    string `json:"evidence_ref,omitempty"`
}

// IsCIMissedDefect reports whether this entry is a real defect that slipped past standard CI.
func (e CorpusEntry) IsCIMissedDefect() bool {
	return e.DefectLabel == "defective" && e.CIPassStatus == "passed"
}

// LoadCorpus reads and validates a corpus manifest JSON file.
func LoadCorpus(path string) (*CorpusManifest, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read corpus %s: %w", path, err)
	}
	var m CorpusManifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return nil, fmt.Errorf("parse corpus %s: %w", path, err)
	}
	if err := ValidateCorpus(&m); err != nil {
		return nil, err
	}
	return &m, nil
}

// ValidateCorpus enforces corpus scale, diversity, SHA format, label vocabulary,
// and public-repository hygiene invariants.
func ValidateCorpus(m *CorpusManifest) error {
	if m == nil {
		return fmt.Errorf("corpus manifest is nil")
	}
	if m.Schema != CorpusSchemaVersion {
		return fmt.Errorf("unexpected corpus schema %q (want %q)", m.Schema, CorpusSchemaVersion)
	}
	if strings.TrimSpace(m.Version) == "" {
		return fmt.Errorf("corpus version must be non-empty")
	}
	if strings.TrimSpace(m.LabelingCriteria) == "" {
		return fmt.Errorf("corpus labeling_criteria must be documented")
	}
	if len(m.Entries) < MinCorpusEntries {
		return fmt.Errorf("corpus has %d entries, need at least %d", len(m.Entries), MinCorpusEntries)
	}

	seenIDs := make(map[string]struct{}, len(m.Entries))
	seenPairs := make(map[string]struct{}, len(m.Entries))
	repos := make(map[string]int)
	cleanCount := 0
	defectiveCount := 0
	ciMissedCount := 0

	for i, e := range m.Entries {
		if strings.TrimSpace(e.ID) == "" {
			return fmt.Errorf("entry[%d]: id is required", i)
		}
		if _, dup := seenIDs[e.ID]; dup {
			return fmt.Errorf("entry[%d]: duplicate id %q", i, e.ID)
		}
		seenIDs[e.ID] = struct{}{}

		if strings.TrimSpace(e.Repo) == "" {
			return fmt.Errorf("entry[%d] (%s): repo is required", i, e.ID)
		}
		if !strings.HasPrefix(e.RepoURL, "https://github.com/") {
			return fmt.Errorf("entry[%d] (%s): repo_url %q must be a public https://github.com/ URL", i, e.ID, e.RepoURL)
		}
		if strings.Contains(e.RepoURL, "@") || strings.Contains(e.RepoURL, "token") {
			return fmt.Errorf("entry[%d] (%s): repo_url must not contain credentials", i, e.ID)
		}
		if strings.TrimSpace(e.Language) == "" {
			return fmt.Errorf("entry[%d] (%s): language is required", i, e.ID)
		}
		if !isSHA40(e.BaseSHA) {
			return fmt.Errorf("entry[%d] (%s): base_sha %q must be 40-char lowercase hex", i, e.ID, e.BaseSHA)
		}
		if !isSHA40(e.HeadSHA) {
			return fmt.Errorf("entry[%d] (%s): head_sha %q must be 40-char lowercase hex", i, e.ID, e.HeadSHA)
		}
		if e.BaseSHA == e.HeadSHA {
			return fmt.Errorf("entry[%d] (%s): base_sha and head_sha must differ", i, e.ID)
		}
		pairKey := e.Repo + ":" + e.BaseSHA + ".." + e.HeadSHA
		if _, dup := seenPairs[pairKey]; dup {
			return fmt.Errorf("entry[%d] (%s): duplicate commit range %s", i, e.ID, pairKey)
		}
		seenPairs[pairKey] = struct{}{}

		switch e.DefectLabel {
		case "clean":
			cleanCount++
			if e.DefectCategory != "none" {
				return fmt.Errorf("entry[%d] (%s): clean entry must have defect_category \"none\", got %q", i, e.ID, e.DefectCategory)
			}
		case "defective":
			defectiveCount++
			if strings.TrimSpace(e.DefectCategory) == "" || e.DefectCategory == "none" {
				return fmt.Errorf("entry[%d] (%s): defective entry must have non-none defect_category", i, e.ID)
			}
		default:
			return fmt.Errorf("entry[%d] (%s): invalid defect_label %q (want clean or defective)", i, e.ID, e.DefectLabel)
		}

		switch e.CIPassStatus {
		case "passed", "failed":
		default:
			return fmt.Errorf("entry[%d] (%s): invalid ci_pass_status %q (want passed or failed)", i, e.ID, e.CIPassStatus)
		}
		if e.IsCIMissedDefect() {
			ciMissedCount++
		}
		repos[e.Repo]++
	}

	if len(repos) < MinCorpusRepos {
		return fmt.Errorf("corpus spans %d repositories, need at least %d", len(repos), MinCorpusRepos)
	}
	if cleanCount == 0 || defectiveCount == 0 {
		return fmt.Errorf("corpus must contain both clean (%d) and defective (%d) entries", cleanCount, defectiveCount)
	}
	if ciMissedCount == 0 {
		return fmt.Errorf("corpus must contain at least one CI-missed defect (defect_label=defective && ci_pass_status=passed)")
	}
	return nil
}

func isSHA40(s string) bool {
	if len(s) != 40 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}
