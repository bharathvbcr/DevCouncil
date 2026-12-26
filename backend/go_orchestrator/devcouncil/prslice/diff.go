package prslice

import (
	"context"
	"fmt"
	"regexp"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const rangeDiffReadLimit = 32 << 20

var hunkHeaderRe = regexp.MustCompile(`^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@`)

// ExtractRangeDiff extracts the unified diff between baseRev and headRev using
// a guarded proc.GitSession, applies secret-path withholding, and returns a
// devcouncil.DiffResult compatible with devcouncil/diff.go.
func ExtractRangeDiff(ctx context.Context, root, baseRev, headRev string) (devcouncil.DiffResult, error) {
	if !gitrev.IsRefToken(baseRev) {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("invalid base revision %q", baseRev),
		}
	}
	if !gitrev.IsRefToken(headRev) {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeInvalidInput,
			Message: fmt.Sprintf("invalid head revision %q", headRev),
		}
	}
	git, err := proc.NewGitSession(root)
	if err != nil {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: "could not initialize guarded git session",
			Cause:   err,
		}
	}
	ctx, cancel := context.WithTimeout(ctx, devcouncil.DiffTimeout)
	defer cancel()

	revRange := baseRev + ".." + headRev
	diffRes, err := git.Run(ctx, rangeDiffReadLimit, "diff", "--no-renames", revRange)
	if err != nil && diffRes.ExitCode == 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: "git diff failed",
			Cause:   err,
		}
	}
	if diffRes.ExitCode != 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: fmt.Sprintf("git diff exited %d: %s", diffRes.ExitCode, strings.TrimSpace(string(diffRes.Stderr))),
		}
	}

	numRes, err := git.Run(ctx, rangeDiffReadLimit, "diff", "--no-renames", "--numstat", revRange)
	if err != nil && numRes.ExitCode == 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: "git diff --numstat failed",
			Cause:   err,
		}
	}
	if numRes.ExitCode != 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: fmt.Sprintf("git diff --numstat exited %d: %s", numRes.ExitCode, strings.TrimSpace(string(numRes.Stderr))),
		}
	}

	nameRes, err := git.Run(ctx, rangeDiffReadLimit, "diff", "--no-renames", "--name-status", "-z", revRange)
	if err != nil && nameRes.ExitCode == 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: "git diff --name-status failed",
			Cause:   err,
		}
	}
	if nameRes.ExitCode != 0 {
		return devcouncil.DiffResult{}, &SliceError{
			Code:    ErrCodeDiffFailed,
			Message: fmt.Sprintf("git diff --name-status exited %d: %s", nameRes.ExitCode, strings.TrimSpace(string(nameRes.Stderr))),
		}
	}

	statusByPath := parseNameStatusZ(string(nameRes.Stdout))
	files := parseNumstat(string(numRes.Stdout), statusByPath)

	unified, withheldNames := policy.WithholdSecretDiff(string(diffRes.Stdout))
	withheld := make(map[string]struct{}, len(withheldNames))
	for _, name := range withheldNames {
		withheld[name] = struct{}{}
	}
	for i := range files {
		if _, named := withheld[files[i].Path]; named || policy.SecretPathSpelling(files[i].Path) {
			files[i].Withheld = policy.WithheldSecretPath
		}
	}

	return devcouncil.DiffResult{
		OK:          true,
		Files:       files,
		UnifiedDiff: unified,
		Truncated:   diffRes.Truncated,
	}, nil
}

// ParseUnifiedDiff parses a unified diff string (e.g. from devcouncil.DiffResult.UnifiedDiff)
// into per-file DiffHunk items, skipping secret paths and recording exact post-image
// line ranges and changed-line counts. A hunk's body is the number of lines its
// header announces: an added or deleted line can itself read like a header, such
// as a deleted SQL comment ("--- drop") or an added "+++ b/x".
func ParseUnifiedDiff(unified string) []DiffHunk {
	if strings.TrimSpace(unified) == "" {
		return nil
	}
	// Apply secret-path withholding defensively in case callers pass raw diff text.
	sanitized, _ := policy.WithholdSecretDiff(unified)

	lines := strings.Split(sanitized, "\n")
	var (
		hunks       []DiffHunk
		currentFile string
		inHunk      bool
		cur         DiffHunk
		bodyLines   []string
		// Pre- and post-image lines the current hunk still owes.
		oldLeft, newLeft int
	)

	flush := func() {
		if !inHunk || currentFile == "" || policy.SecretPathSpelling(currentFile) {
			inHunk = false
			bodyLines = nil
			return
		}
		cur.Body = strings.Join(bodyLines, "\n")
		cur.Tokens = estimateHunkTokens(cur)
		hunks = append(hunks, cur)
		inHunk = false
		bodyLines = nil
	}

	for _, line := range lines {
		if oldLeft > 0 || newLeft > 0 {
			body := true
			switch {
			case strings.HasPrefix(line, "+"):
				cur.Additions++
				newLeft--
			case strings.HasPrefix(line, "-"):
				cur.Deletions++
				oldLeft--
			case line == "" || line[0] == ' ':
				// Some tools strip the space of an empty context line.
				oldLeft--
				newLeft--
			case line[0] == '\\':
				// "\ No newline at end of file" belongs to the line before it.
			default:
				// The hunk was cut short, or its counts are wrong.
				body = false
			}
			if body {
				// A hunk that is not kept is still counted through, so its text
				// cannot name the file of the next one.
				bodyLines = append(bodyLines, line)
				continue
			}
			oldLeft, newLeft = 0, 0
		}
		if inHunk && strings.HasPrefix(line, "\\") {
			bodyLines = append(bodyLines, line)
			continue
		}
		if strings.HasPrefix(line, "diff --git ") {
			flush()
			currentFile = parseDiffGitPath(line)
			continue
		}
		if strings.HasPrefix(line, "+++ b/") {
			path := strings.TrimPrefix(line, "+++ b/")
			path = strings.ReplaceAll(strings.TrimSpace(path), "\\", "/")
			if path != "" && path != "/dev/null" {
				currentFile = path
			}
			continue
		}
		if strings.HasPrefix(line, "@@ ") {
			flush()
			oldStart, oldCount, newStart, newCount, ok := parseHunkHeader(line)
			if !ok {
				continue
			}
			oldLeft, newLeft = oldCount, newCount
			if currentFile == "" || policy.SecretPathSpelling(currentFile) {
				continue
			}
			inHunk = true
			cur = DiffHunk{
				FilePath: currentFile,
				Header:   line,
				OldStart: oldStart,
				OldCount: oldCount,
				NewStart: newStart,
				NewCount: newCount,
			}
			bodyLines = nil
		}
	}
	flush()
	return hunks
}

func parseDiffGitPath(line string) string {
	// Format: diff --git a/<path> b/<path>
	rest := strings.TrimPrefix(line, "diff --git ")
	idx := strings.Index(rest, " b/")
	if idx < 0 {
		return ""
	}
	path := strings.TrimSpace(rest[idx+3:])
	return strings.ReplaceAll(path, "\\", "/")
}

func parseHunkHeader(line string) (oldStart, oldCount, newStart, newCount int, ok bool) {
	m := hunkHeaderRe.FindStringSubmatch(line)
	if len(m) < 5 {
		return 0, 0, 0, 0, false
	}
	oldStart, _ = strconv.Atoi(m[1])
	if m[2] == "" {
		oldCount = 1
	} else {
		oldCount, _ = strconv.Atoi(m[2])
	}
	newStart, _ = strconv.Atoi(m[3])
	if m[4] == "" {
		newCount = 1
	} else {
		newCount, _ = strconv.Atoi(m[4])
	}
	return oldStart, oldCount, newStart, newCount, true
}

func parseNameStatusZ(data string) map[string]string {
	statusByPath := map[string]string{}
	parts := strings.Split(data, "\x00")
	for i := 0; i < len(parts); {
		status := parts[i]
		if status == "" {
			i++
			continue
		}
		kind := status[0]
		if (kind == 'R' || kind == 'C') && i+2 < len(parts) {
			newPath := strings.ReplaceAll(parts[i+2], "\\", "/")
			if newPath != "" {
				statusByPath[newPath] = status
			}
			i += 3
			continue
		}
		if i+1 < len(parts) {
			path := strings.ReplaceAll(parts[i+1], "\\", "/")
			if path != "" {
				statusByPath[path] = status
			}
			i += 2
			continue
		}
		break
	}
	return statusByPath
}

func parseNumstat(data string, statusByPath map[string]string) []devcouncil.DiffFile {
	files := make([]devcouncil.DiffFile, 0)
	for _, line := range strings.Split(data, "\n") {
		if line == "" {
			continue
		}
		parts := strings.Split(line, "\t")
		if len(parts) < 3 {
			continue
		}
		addedStr, deletedStr, filePath := parts[0], parts[1], parts[len(parts)-1]
		filePath = strings.ReplaceAll(filePath, "\\", "/")
		additions, err := strconv.Atoi(addedStr)
		if err != nil {
			additions = 0
		}
		deletions, err := strconv.Atoi(deletedStr)
		if err != nil {
			deletions = 0
		}
		status := statusByPath[filePath]
		if status == "" {
			status = "M"
		}
		files = append(files, devcouncil.DiffFile{
			Path:      filePath,
			Status:    status,
			Additions: additions,
			Deletions: deletions,
		})
	}
	return files
}
