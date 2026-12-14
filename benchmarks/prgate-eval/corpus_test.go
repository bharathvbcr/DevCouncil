package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestCommittedCorpusManifestValid(t *testing.T) {
	m, err := LoadCorpus("corpus.json")
	if err != nil {
		t.Fatalf("committed corpus.json failed validation: %v", err)
	}
	if len(m.Entries) < MinCorpusEntries {
		t.Fatalf("expected >= %d entries, got %d", MinCorpusEntries, len(m.Entries))
	}
}

func TestValidateCorpusRejectsSmallOrPrivateCorpus(t *testing.T) {
	small := &CorpusManifest{
		Schema:           CorpusSchemaVersion,
		Version:          "test",
		LabelingCriteria: "documented",
		Entries: []CorpusEntry{
			{
				ID:             "x1",
				Repo:           "DevCouncil",
				RepoURL:        "https://github.com/bharathvbcr/DevCouncil",
				Language:       "go",
				BaseSHA:        "0000000000000000000000000000000000000001",
				HeadSHA:        "0000000000000000000000000000000000000002",
				DefectLabel:    "defective",
				DefectCategory: "post_merge_bug_fix",
				CIPassStatus:   "passed",
			},
		},
	}
	if err := ValidateCorpus(small); err == nil {
		t.Fatal("expected error for corpus smaller than 100 entries")
	}
}

func TestReplayPinnedPRGateFixturesOffline(t *testing.T) {
	dir := filepath.Join("testdata", "fixtures")
	if _, err := os.Stat(filepath.Join(dir, "index.json")); err != nil {
		t.Fatalf("missing pinned fixtures index.json: %v", err)
	}
	n, err := ReplayFixtures(dir)
	if err != nil {
		t.Fatalf("ReplayFixtures failed: %v", err)
	}
	if n < 3 {
		t.Fatalf("expected at least 3 pinned fixtures, replayed %d", n)
	}
}
