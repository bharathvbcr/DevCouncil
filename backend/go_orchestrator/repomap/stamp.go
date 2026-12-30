package repomap

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strings"
)

const (
	// ArtifactStampVersion is the sidecar schema written by devmap-query (`<db>.artifacts.json`).
	ArtifactStampVersion = 3
	// ConsumerMapEngine is the map_engine value emitted by devmap-rust.
	ConsumerMapEngine = "devmap-rust"
	// MaxStampBytes bounds stamp reads so a corrupt/runaway file is refused cleanly.
	MaxStampBytes int64 = 16 << 20
)

// ArtifactRecord describes one stamped output artifact on disk.
type ArtifactRecord struct {
	Role         string  `json:"role"`
	Path         string  `json:"path"`
	Len          uint64  `json:"len"`
	MtimeNs      int64   `json:"mtime_ns"`
	Ino          uint64  `json:"ino"`
	CtimeNs      int64   `json:"ctime_ns"`
	ContentHash  *uint64 `json:"content_hash,omitempty"`
	GenerationID *int    `json:"generation_id,omitempty"`
}

// ArtifactStamp is the `<db>.artifacts.json` sidecar written beside the SQLite store.
type ArtifactStamp struct {
	Version             int              `json:"version"`
	Writer              string           `json:"writer"`
	MapEngine           string           `json:"map_engine"`
	GeneratedHead       *string          `json:"generated_head"`
	Inputs              map[string]any   `json:"inputs"`
	Outputs             []ArtifactRecord `json:"outputs"`
	GenerationID        int              `json:"-"`
	IndexedHash         string           `json:"-"`
	ContentFingerprint  string           `json:"-"`
	InventoryCappedFrom *int             `json:"-"`
	parseIssues         []string
}

// RepoMapStamp summarizes freshness and provenance fields from `repo_map.json`.
type RepoMapStamp struct {
	MapEngine           string `json:"map_engine"`
	GeneratedHead       string `json:"generated_head"`
	IndexedHash         string `json:"indexed_hash"`
	ContentFingerprint  string `json:"content_fingerprint"`
	GraphDegraded       bool   `json:"graph_degraded"`
	GraphDegradedReason string `json:"graph_degraded_reason"`
	Freshness           struct {
		HeadSHA      string `json:"head_sha"`
		GenerationID int    `json:"generation_id"`
		PendingCount int    `json:"pending_count"`
		Stamped      struct {
			GeneratedHead       *string `json:"generated_head"`
			IndexedHash         *string `json:"indexed_hash"`
			ContentFingerprint  *string `json:"content_fingerprint"`
			InventoryCappedFrom *int    `json:"inventory_capped_from"`
		} `json:"stamped"`
	} `json:"freshness"`
	Meta struct {
		DevmapRust struct {
			InventoryCappedFrom *int `json:"inventory_capped_from"`
		} `json:"devmap_rust"`
	} `json:"meta"`
	InventoryCappedFrom *int `json:"-"`
	capMismatch         bool
}

// ReadArtifactStamp reads and decodes `<db>.artifacts.json` under MaxStampBytes.
func ReadArtifactStamp(stampPath string) (*ArtifactStamp, error) {
	file, err := os.Open(stampPath)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading artifact stamp %s: %w", stampPath, err)
	}
	defer file.Close()

	raw, err := readBounded(file, MaxStampBytes)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading artifact stamp %s: %w", stampPath, err)
	}
	return decodeArtifactStamp(raw, stampPath)
}

// decodeArtifactStamp decodes an artifact stamp already read.
func decodeArtifactStamp(raw []byte, stampPath string) (*ArtifactStamp, error) {
	var stamp ArtifactStamp
	if err := json.Unmarshal(raw, &stamp); err != nil {
		return nil, fmt.Errorf("repomap: %s is not a valid artifact stamp: %w", stampPath, err)
	}
	if gen, ok, issue := intInput(stamp.Inputs, "generation_id"); issue != "" {
		stamp.parseIssues = append(stamp.parseIssues, issue)
	} else if ok {
		stamp.GenerationID = gen
	}
	if hash, ok, issue := stringInput(stamp.Inputs, "indexed_hash"); issue != "" {
		stamp.parseIssues = append(stamp.parseIssues, issue)
	} else if ok {
		stamp.IndexedHash = hash
	}
	if fp, ok, issue := stringInput(stamp.Inputs, "content_fingerprint"); issue != "" {
		stamp.parseIssues = append(stamp.parseIssues, issue)
	} else if ok {
		stamp.ContentFingerprint = fp
	}
	if capped, ok, issue := intInput(stamp.Inputs, "inventory_capped_from"); issue != "" {
		stamp.parseIssues = append(stamp.parseIssues, issue)
	} else if ok {
		stamp.InventoryCappedFrom = &capped
	}
	return &stamp, nil
}

// Validate checks whether the artifact stamp is complete, uncapped, and matches expectedGeneration.
// A stamp built from a capped inventory always returns at least one reason and is never fresh.
func (s *ArtifactStamp) Validate(expectedGeneration int) []string {
	var reasons []string
	if s.Version != ArtifactStampVersion {
		reasons = append(reasons, fmt.Sprintf(
			"artifact stamp version is %d, expected %d", s.Version, ArtifactStampVersion))
	}
	if s.MapEngine != ConsumerMapEngine {
		reasons = append(reasons, fmt.Sprintf(
			"artifact stamp map_engine is %q, expected %q", s.MapEngine, ConsumerMapEngine))
	}
	reasons = append(reasons, s.parseIssues...)
	if s.InventoryCappedFrom != nil {
		reasons = append(reasons, fmt.Sprintf(
			"artifact stamp inventory was capped (inventory_capped_from %d); a capped inventory is never fresh",
			*s.InventoryCappedFrom))
	}
	if expectedGeneration > 0 && s.GenerationID != expectedGeneration {
		reasons = append(reasons, fmt.Sprintf(
			"artifact stamp generation is %d, store generation is %d",
			s.GenerationID, expectedGeneration))
	}
	if s.IndexedHash == "" {
		reasons = append(reasons, "artifact stamp carries no indexed_hash")
	}
	if s.ContentFingerprint == "" {
		reasons = append(reasons, "artifact stamp carries no content_fingerprint")
	} else if !strings.Contains(s.ContentFingerprint, ":") {
		reasons = append(reasons, fmt.Sprintf(
			"artifact stamp content_fingerprint %q has no scheme prefix", s.ContentFingerprint))
	}
	return reasons
}

// IsFreshFor returns true only when Validate(expectedGeneration) reports zero issues.
func (s *ArtifactStamp) IsFreshFor(expectedGeneration int) bool {
	return len(s.Validate(expectedGeneration)) == 0
}

// ReadRepoMapStamp reads and decodes the stamp fields of `repo_map.json`.
func ReadRepoMapStamp(mapPath string) (*RepoMapStamp, error) {
	file, err := os.Open(mapPath)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading repo map %s: %w", mapPath, err)
	}
	defer file.Close()

	raw, err := readBounded(file, MaxGraphBytes)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading repo map %s: %w", mapPath, err)
	}
	return decodeRepoMapStamp(raw, mapPath)
}

// decodeRepoMapStamp decodes the stamp fields from a repo map already read.
func decodeRepoMapStamp(raw []byte, mapPath string) (*RepoMapStamp, error) {
	var stamp RepoMapStamp
	if err := json.Unmarshal(raw, &stamp); err != nil {
		return nil, fmt.Errorf("repomap: %s is not valid repo map JSON: %w", mapPath, err)
	}
	stampedCap := stamp.Freshness.Stamped.InventoryCappedFrom
	metaCap := stamp.Meta.DevmapRust.InventoryCappedFrom
	switch {
	case stampedCap != nil && metaCap != nil && *stampedCap != *metaCap:
		stamp.capMismatch = true
		c := *stampedCap
		stamp.InventoryCappedFrom = &c
	case stampedCap != nil:
		c := *stampedCap
		stamp.InventoryCappedFrom = &c
	case metaCap != nil:
		c := *metaCap
		stamp.InventoryCappedFrom = &c
	}
	return &stamp, nil
}

// Validate checks whether `repo_map.json`'s stamp is uncapped, healthy, and matches expectedGeneration.
func (s *RepoMapStamp) Validate(expectedGeneration int) []string {
	reasons := s.unfresh(expectedGeneration)
	if s.GraphDegraded {
		reasons = append(reasons, s.degradedReason())
	}
	return reasons
}

// degradedReason is the producer's own report that its analysis was partial.
func (s *RepoMapStamp) degradedReason() string {
	return fmt.Sprintf("repo map graph is degraded (%s)", s.GraphDegradedReason)
}

// unfresh is Validate without the partial-analysis check: the reasons the stamp
// does not show which tree and generation the map describes.
func (s *RepoMapStamp) unfresh(expectedGeneration int) []string {
	var reasons []string
	if s.MapEngine != ConsumerMapEngine {
		reasons = append(reasons, fmt.Sprintf(
			"repo map map_engine is %q, expected %q", s.MapEngine, ConsumerMapEngine))
	}
	if s.capMismatch {
		reasons = append(reasons,
			"repo map carries conflicting inventory_capped_from values between freshness.stamped and meta.devmap_rust")
	}
	if s.InventoryCappedFrom != nil {
		reasons = append(reasons, fmt.Sprintf(
			"repo map freshness inventory was capped (inventory_capped_from %d); a capped inventory is never fresh",
			*s.InventoryCappedFrom))
	}
	if s.Freshness.PendingCount > 0 {
		reasons = append(reasons, fmt.Sprintf(
			"repo map has %d pending file(s)", s.Freshness.PendingCount))
	}
	if expectedGeneration > 0 && s.Freshness.GenerationID != expectedGeneration {
		reasons = append(reasons, fmt.Sprintf(
			"repo map generation is %d, store generation is %d",
			s.Freshness.GenerationID, expectedGeneration))
	}
	if s.IndexedHash == "" {
		reasons = append(reasons, "repo map carries no indexed_hash")
	}
	if s.ContentFingerprint == "" {
		reasons = append(reasons, "repo map carries no content_fingerprint")
	} else if !strings.Contains(s.ContentFingerprint, ":") {
		reasons = append(reasons, fmt.Sprintf(
			"repo map content_fingerprint %q has no scheme prefix", s.ContentFingerprint))
	}
	if s.Freshness.Stamped.IndexedHash != nil && *s.Freshness.Stamped.IndexedHash != s.IndexedHash {
		reasons = append(reasons, "repo map top-level indexed_hash disagrees with freshness.stamped.indexed_hash")
	}
	if s.Freshness.Stamped.ContentFingerprint != nil && *s.Freshness.Stamped.ContentFingerprint != s.ContentFingerprint {
		reasons = append(reasons, "repo map top-level content_fingerprint disagrees with freshness.stamped.content_fingerprint")
	}
	return reasons
}

// IsFreshFor returns true only when Validate(expectedGeneration) reports zero issues.
func (s *RepoMapStamp) IsFreshFor(expectedGeneration int) bool {
	return len(s.Validate(expectedGeneration)) == 0
}

func intInput(inputs map[string]any, key string) (int, bool, string) {
	raw, exists := inputs[key]
	if !exists || raw == nil {
		return 0, false, ""
	}
	f, ok := raw.(float64)
	if !ok || math.Trunc(f) != f || f < 0 || f > float64(math.MaxInt) {
		return 0, false, fmt.Sprintf("artifact stamp input %q is not a valid non-negative integer", key)
	}
	return int(f), true, ""
}

func stringInput(inputs map[string]any, key string) (string, bool, string) {
	raw, exists := inputs[key]
	if !exists || raw == nil {
		return "", false, ""
	}
	s, ok := raw.(string)
	if !ok {
		return "", false, fmt.Sprintf("artifact stamp input %q is not a string", key)
	}
	return s, true, ""
}
