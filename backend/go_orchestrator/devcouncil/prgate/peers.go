package prgate

import (
	"encoding/json"
	"fmt"
	"os"
	"strconv"
	"strings"
)

const maxPeerManifestBytes = 8 * 1024 * 1024 // 8 MiB cap on peer-seeds manifest

type peerSeedsManifest struct {
	Peers []PeerBranch `json:"peers"`
}

// LoadPeerSeedsManifest reads a bounded JSON manifest of peer branches/seeds
// (accepting either `{"peers": [...]}` or a top-level `[...]` array) and caps
// the returned slice at maxPeers. When the manifest exceeds maxPeers, truncated
// is true so callers can mark the collision check incomplete.
func LoadPeerSeedsManifest(path string, maxPeers int) ([]PeerBranch, bool, error) {
	if maxPeers <= 0 {
		return nil, true, fmt.Errorf("maxPeers must be > 0 (got %d)", maxPeers)
	}
	info, err := os.Stat(path)
	if err != nil {
		return nil, true, fmt.Errorf("read --peer-seeds: %w", err)
	}
	if info.Size() > maxPeerManifestBytes {
		return nil, true, fmt.Errorf("--peer-seeds manifest exceeds %d bytes", maxPeerManifestBytes)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, true, fmt.Errorf("read --peer-seeds: %w", err)
	}
	var m peerSeedsManifest
	if err := json.Unmarshal(raw, &m); err != nil {
		var arr []PeerBranch
		if arrErr := json.Unmarshal(raw, &arr); arrErr != nil {
			return nil, true, fmt.Errorf("parse --peer-seeds: %w", err)
		}
		m.Peers = arr
	}
	truncated := false
	if len(m.Peers) > maxPeers {
		m.Peers = m.Peers[:maxPeers]
		truncated = true
	}
	return m.Peers, truncated, nil
}

// ParseCSVRefs splits a comma-separated peer ref string into trimmed,
// deduplicated refs preserving order.
func ParseCSVRefs(raw string) []string {
	var out []string
	seen := make(map[string]struct{})
	for _, part := range strings.Split(raw, ",") {
		trimmed := strings.TrimSpace(part)
		if trimmed == "" {
			continue
		}
		if _, dup := seen[trimmed]; dup {
			continue
		}
		seen[trimmed] = struct{}{}
		out = append(out, trimmed)
	}
	return out
}

// ParseUnifiedZeroHunks parses `git diff --unified=0` output into per-file
// 1-based line ranges on the old (base) side so peer edits can be intersected
// against DevMap blast seeds without rebuilding indexes per peer.
func ParseUnifiedZeroHunks(diff string) map[string][]LineRange {
	out := make(map[string][]LineRange)
	var currentFile string
	for _, line := range strings.Split(diff, "\n") {
		if strings.HasPrefix(line, "+++ b/") {
			currentFile = strings.TrimPrefix(line, "+++ b/")
			continue
		}
		if strings.HasPrefix(line, "+++ /dev/null") {
			currentFile = ""
			continue
		}
		if currentFile == "" || !strings.HasPrefix(line, "@@ ") {
			continue
		}
		if r, ok := parseHunkOldRange(line); ok {
			out[currentFile] = append(out[currentFile], r)
		}
	}
	return out
}

func parseHunkOldRange(header string) (LineRange, bool) {
	fields := strings.Fields(header)
	if len(fields) < 3 || !strings.HasPrefix(fields[1], "-") {
		return LineRange{}, false
	}
	oldPart := strings.TrimPrefix(fields[1], "-")
	startStr, countStr, hasCount := strings.Cut(oldPart, ",")
	start, err := strconv.Atoi(startStr)
	if err != nil {
		return LineRange{}, false
	}
	count := 1
	if hasCount {
		c, err := strconv.Atoi(countStr)
		if err != nil {
			return LineRange{}, false
		}
		count = c
	}
	if count == 0 {
		if start < 1 {
			start = 1
		}
		return LineRange{Start: start, End: start}, true
	}
	if start < 1 {
		start = 1
	}
	return LineRange{Start: start, End: start + count - 1}, true
}
