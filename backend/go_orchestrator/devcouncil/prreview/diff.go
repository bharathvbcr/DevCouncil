// Package prreview renders multi-persona pull-request reviews separately from
// devcouncil/prgate's deterministic static gate vocabulary. It maps findings
// onto current unified diff hunks, emits GitHub inline suggestion blocks,
// enforces fail-closed egress scrubbing, and builds Ed25519-signed
// dc.PRReviewRecord artifacts.
package prreview

import (
	"strconv"
	"strings"
)

// DiffHunk represents one right-side (new file) contiguous line range present
// in a pull request's unified diff.
type DiffHunk struct {
	StartLine int
	EndLine   int
}

// DiffMap indexes right-side diff hunks by repo-relative file path.
type DiffMap struct {
	Files map[string][]DiffHunk
}

// ContainsLine reports whether (path, line) falls inside a hunk of the current
// pull-request diff so GitHub's Pull Request Review API will accept an inline
// comment on that line.
func (d DiffMap) ContainsLine(path string, line int) bool {
	if line <= 0 || path == "" {
		return false
	}
	clean := normalizeDiffPath(path)
	for _, h := range d.Files[clean] {
		if line >= h.StartLine && line <= h.EndLine {
			return true
		}
	}
	return false
}

// ContainsRange reports whether [startLine, endLine] lies within a single hunk
// of path in the current diff.
func (d DiffMap) ContainsRange(path string, startLine, endLine int) bool {
	if startLine <= 0 || endLine < startLine || path == "" {
		return false
	}
	clean := normalizeDiffPath(path)
	for _, h := range d.Files[clean] {
		if startLine >= h.StartLine && endLine <= h.EndLine {
			return true
		}
	}
	return false
}

// ParseUnifiedDiff parses a unified git diff and records every right-side
// (`+newStart,newCount`) hunk range per file.
func ParseUnifiedDiff(diff string) DiffMap {
	out := DiffMap{Files: make(map[string][]DiffHunk)}
	var currentPath string

	for _, line := range strings.Split(diff, "\n") {
		if strings.HasPrefix(line, "+++ ") {
			target := strings.TrimSpace(strings.TrimPrefix(line, "+++ "))
			if target == "/dev/null" {
				currentPath = ""
				continue
			}
			target = strings.TrimPrefix(target, "b/")
			currentPath = normalizeDiffPath(target)
			continue
		}
		if strings.HasPrefix(line, "@@ ") && currentPath != "" {
			start, count, ok := parseNewHunkRange(line)
			if !ok || count <= 0 {
				continue
			}
			out.Files[currentPath] = append(out.Files[currentPath], DiffHunk{
				StartLine: start,
				EndLine:   start + count - 1,
			})
		}
	}
	return out
}

func parseNewHunkRange(header string) (int, int, bool) {
	// Format: @@ -oldStart[,oldCount] +newStart[,newCount] @@ ...
	plusIdx := strings.Index(header, "+")
	if plusIdx == -1 {
		return 0, 0, false
	}
	rest := header[plusIdx+1:]
	endIdx := strings.IndexAny(rest, " \t@")
	if endIdx != -1 {
		rest = rest[:endIdx]
	}
	startStr, countStr, hasComma := strings.Cut(rest, ",")
	start, err := strconv.Atoi(startStr)
	if err != nil || start <= 0 {
		return 0, 0, false
	}
	if !hasComma {
		return start, 1, true
	}
	count, err := strconv.Atoi(countStr)
	if err != nil || count < 0 {
		return 0, 0, false
	}
	return start, count, true
}

func normalizeDiffPath(p string) string {
	p = strings.TrimSpace(p)
	p = strings.TrimPrefix(p, "./")
	p = strings.TrimPrefix(p, "a/")
	p = strings.TrimPrefix(p, "b/")
	return p
}
