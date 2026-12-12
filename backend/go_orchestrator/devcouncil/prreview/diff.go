package prreview

import (
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// SanitizeDiff strips prompt-injection comments from a unified diff and bounds
// its byte length while keeping line alignment intact.
func SanitizeDiff(rawDiff string, maxBytes int) string {
	if maxBytes <= 0 {
		maxBytes = DefaultMaxDiffBytes
	}
	cleaned := verify.StripComments(rawDiff)
	if len(cleaned) <= maxBytes {
		return cleaned
	}
	cut := maxBytes
	if nl := strings.LastIndexByte(cleaned[:cut], '\n'); nl > 0 {
		cut = nl
	}
	return cleaned[:cut] + "\n... [diff truncated]\n"
}

// ParseValidRightLines parses a unified git diff and returns the set of valid
// RIGHT-side (new-file) line numbers per repo-relative path that GitHub's
// Pull Request Review API accepts for inline comments.
func ParseValidRightLines(diff string) map[string]map[int]bool {
	valid := make(map[string]map[int]bool)
	var currentPath string
	rightLine := 0
	inHunk := false

	for _, line := range strings.Split(diff, "\n") {
		if strings.HasPrefix(line, "+++ ") {
			path := strings.TrimSpace(strings.TrimPrefix(line, "+++ "))
			path = strings.TrimPrefix(path, "b/")
			if path == "/dev/null" || gitrev.CheckRepoPath(path) != nil {
				currentPath = ""
			} else {
				currentPath = path
				if valid[currentPath] == nil {
					valid[currentPath] = make(map[int]bool)
				}
			}
			inHunk = false
			continue
		}
		if strings.HasPrefix(line, "diff --git ") {
			inHunk = false
			continue
		}
		if strings.HasPrefix(line, "@@ ") && currentPath != "" {
			if start, ok := parseRightHunkStart(line); ok {
				rightLine = start
				inHunk = true
			} else {
				inHunk = false
			}
			continue
		}
		if !inHunk || currentPath == "" {
			continue
		}
		if strings.HasPrefix(line, "+") && !strings.HasPrefix(line, "+++") {
			valid[currentPath][rightLine] = true
			rightLine++
		} else if strings.HasPrefix(line, " ") {
			valid[currentPath][rightLine] = true
			rightLine++
		} else if strings.HasPrefix(line, "-") && !strings.HasPrefix(line, "---") {
			// Deleted line does not advance right-side line counter.
		} else if strings.HasPrefix(line, "\\") {
			// "\ No newline at end of file"
		}
	}
	return valid
}

func parseRightHunkStart(hunkHeader string) (int, bool) {
	// Format: @@ -oldStart[,oldCount] +newStart[,newCount] @@ ...
	idx := strings.Index(hunkHeader, "+")
	if idx < 0 {
		return 0, false
	}
	rest := hunkHeader[idx+1:]
	end := strings.IndexAny(rest, ", ")
	if end > 0 {
		rest = rest[:end]
	}
	n, err := strconv.Atoi(rest)
	if err != nil || n <= 0 {
		return 0, false
	}
	return n, true
}

// CountChangedFiles counts distinct files present in a unified diff.
func CountChangedFiles(diff string) int {
	seen := make(map[string]bool)
	for _, line := range strings.Split(diff, "\n") {
		if strings.HasPrefix(line, "+++ ") {
			p := strings.TrimSpace(strings.TrimPrefix(line, "+++ "))
			p = strings.TrimPrefix(p, "b/")
			if p != "" && p != "/dev/null" {
				seen[p] = true
			}
		}
	}
	return len(seen)
}
