package policy

import (
	"context"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

const (
	maxGitMetadataBytes      = 4096
	maxRelocationClimbDepth  = 4
	minRelativePathsGitMajor = 2
	minRelativePathsGitMinor = 48
)

// worktreeRepairTimeout bounds one repair of a relocated worktree, and
// gitVersionTimeout the question which git it is.
var (
	worktreeRepairTimeout = 10 * time.Second
	gitVersionTimeout     = 5 * time.Second
)

var (
	gitRelativePathsMu    sync.Mutex
	gitRelativePathsKnown bool
	gitRelativePathsOK    bool
)

func parseGitVersion(line string) (major, minor, patch int, ok bool) {
	trimmed := strings.TrimSpace(line)
	rest, found := strings.CutPrefix(trimmed, "git version ")
	if !found {
		return 0, 0, 0, false
	}
	fields := strings.FieldsFunc(rest, func(r rune) bool {
		return r < '0' || r > '9'
	})
	if len(fields) == 0 {
		return 0, 0, 0, false
	}
	maj, err := strconv.Atoi(fields[0])
	if err != nil {
		return 0, 0, 0, false
	}
	min := 0
	if len(fields) >= 2 {
		min, err = strconv.Atoi(fields[1])
		if err != nil {
			return 0, 0, 0, false
		}
	}
	pat := 0
	if len(fields) >= 3 {
		pat, err = strconv.Atoi(fields[2])
		if err != nil {
			return 0, 0, 0, false
		}
	}
	return maj, min, pat, true
}

func versionSupportsRelativeWorktreePaths(major, minor int) bool {
	return major > minRelativePathsGitMajor || (major == minRelativePathsGitMajor && minor >= minRelativePathsGitMinor)
}

// gitSupportsRelativeWorktreePaths asks git for its version once. No answer
// means no, for this call only: the next one asks again.
func gitSupportsRelativeWorktreePaths() bool {
	gitRelativePathsMu.Lock()
	defer gitRelativePathsMu.Unlock()
	if gitRelativePathsKnown {
		return gitRelativePathsOK
	}
	ctx, cancel := context.WithTimeout(context.Background(), gitVersionTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "git", "--version")
	proc.ConfigureGroup(cmd)
	out := &proc.CappedBuffer{Limit: maxGitMetadataBytes}
	cmd.Stdout = out
	if err, timedOut := proc.RunBounded(ctx, cmd.Run); err != nil || timedOut || out.Overflowed() {
		return false
	}
	maj, min, _, ok := parseGitVersion(out.String())
	gitRelativePathsKnown = ok
	gitRelativePathsOK = ok && versionSupportsRelativeWorktreePaths(maj, min)
	return gitRelativePathsOK
}

type gitWorktreeIdentity struct {
	checkout  string
	gitDir    string
	commonDir string
}

// SameRegisteredWorktree reports whether candidate resolves to the root of a
// registered Git worktree sharing the same common repository directory as
// baseRoot, returning the canonical worktree root.
//
// It fails closed on empty roots, shell expansions, malformed paths,
// subdirectories inside a worktree, symlinked .git entries, and unverified
// external checkouts whose metadata merely claims baseRoot's common directory.
func SameRegisteredWorktree(baseRoot, candidate string) (string, bool) {
	if baseRoot == "" || candidate == "" || hasExpansion(candidate) {
		return "", false
	}
	if _, bad := malformedPath(candidate); bad {
		return "", false
	}
	baseID, ok := resolveWorktreeIdentity(baseRoot)
	if !ok {
		return "", false
	}
	slashed := filepath.FromSlash(normalizeSlashes(candidate))
	candPath := slashed
	if !filepath.IsAbs(candPath) {
		candPath = filepath.Join(baseID.checkout, candPath)
	}
	candID, ok := resolveWorktreeIdentity(candPath)
	if !ok {
		if tryRepairRelocatedWorktree(candPath, baseID.commonDir) {
			candID, ok = resolveWorktreeIdentity(candPath)
		}
	}
	if !ok || candID.commonDir != baseID.commonDir {
		return "", false
	}
	return candID.checkout, true
}

func resolveWorktreeIdentity(dir string) (gitWorktreeIdentity, bool) {
	return resolveWorktreeIdentityInternal(dir, true)
}

func resolveWorktreeIdentityInternal(dir string, allowRepair bool) (gitWorktreeIdentity, bool) {
	id, dotInfo, ok := readWorktreeIdentity(dir, allowRepair)
	if !ok || !isRegisteredMember(id, dotInfo) {
		return gitWorktreeIdentity{}, false
	}
	return id, true
}

// readWorktreeIdentity reads which git directory the checkout dir uses, as git
// would. Whether that repository knows the checkout is isRegisteredMember's
// question; a submodule's does not record it.
func readWorktreeIdentity(dir string, allowRepair bool) (gitWorktreeIdentity, os.FileInfo, bool) {
	checkout, err := safefile.ResolvePath(dir)
	if err != nil {
		return gitWorktreeIdentity{}, nil, false
	}
	info, err := os.Stat(checkout)
	if err != nil || !info.IsDir() {
		return gitWorktreeIdentity{}, nil, false
	}

	dotgit := filepath.Join(checkout, ".git")
	dotInfo, err := os.Lstat(dotgit)
	if err != nil {
		return gitWorktreeIdentity{}, nil, false
	}

	var gitDir string
	switch {
	case safefile.IsReparsePoint(dotInfo):
		return gitWorktreeIdentity{}, nil, false
	case dotInfo.IsDir():
		resolved, err := safefile.ResolvePath(dotgit)
		if err != nil {
			return gitWorktreeIdentity{}, nil, false
		}
		gitDir = resolved
	case dotInfo.Mode().IsRegular():
		raw, ok := readBoundedRegularFile(dotgit, maxGitMetadataBytes)
		if !ok {
			return gitWorktreeIdentity{}, nil, false
		}
		targetRaw, hasPrefix := gitFilePointer(raw)
		if !hasPrefix {
			return gitWorktreeIdentity{}, nil, false
		}
		targetPath, ok := resolveMetadataTarget(checkout, targetRaw)
		if !ok {
			return gitWorktreeIdentity{}, nil, false
		}
		resolved, err := safefile.ResolvePath(targetPath)
		if err != nil {
			if allowRepair && tryRepairRelocatedWorktree(checkout, "") {
				return readWorktreeIdentity(checkout, false)
			}
			return gitWorktreeIdentity{}, nil, false
		}
		gitDir = resolved
	default:
		// Reject symlinked, device, FIFO, or socket .git entries.
		return gitWorktreeIdentity{}, nil, false
	}

	commonPtr := filepath.Join(gitDir, "commondir")
	commonDir := gitDir
	if _, lerr := os.Lstat(commonPtr); lerr == nil {
		raw, ok := readBoundedRegularFile(commonPtr, maxGitMetadataBytes)
		if !ok {
			return gitWorktreeIdentity{}, nil, false
		}
		targetPath, ok := resolveMetadataTarget(gitDir, raw)
		if !ok {
			return gitWorktreeIdentity{}, nil, false
		}
		resolved, err := safefile.ResolvePath(targetPath)
		if err != nil {
			return gitWorktreeIdentity{}, nil, false
		}
		commonDir = resolved
	} else if !os.IsNotExist(lerr) {
		return gitWorktreeIdentity{}, nil, false
	}

	headInfo, err := os.Lstat(filepath.Join(gitDir, "HEAD"))
	if err != nil || !headInfo.Mode().IsRegular() {
		return gitWorktreeIdentity{}, nil, false
	}
	objInfo, err := os.Stat(filepath.Join(commonDir, "objects"))
	if err != nil || !objInfo.IsDir() {
		return gitWorktreeIdentity{}, nil, false
	}

	id := gitWorktreeIdentity{
		checkout:  checkout,
		gitDir:    gitDir,
		commonDir: commonDir,
	}
	return id, dotInfo, true
}

// extractStaleWorktreeAdmin splits a stale absolute gitdir pointer of the form
// `<oldCommon>/worktrees/<name>` into (`oldCommon`, `name`). Fails closed on
// relative paths, missing `worktrees` segment, or unsafe names.
func extractStaleWorktreeAdmin(rawTarget string) (oldCommon, wtName string, ok bool) {
	trimmed := strings.TrimRight(rawTarget, "\r\n")
	if trimmed == "" {
		return "", "", false
	}
	for _, r := range trimmed {
		if r < 0x20 || r == 0x7f {
			return "", "", false
		}
	}
	cleaned := filepath.Clean(filepath.FromSlash(normalizeSlashes(trimmed)))
	if !filepath.IsAbs(cleaned) {
		return "", "", false
	}
	name := filepath.Base(cleaned)
	if name == "" || name == "." || name == ".." || strings.ContainsAny(name, `/\`) {
		return "", "", false
	}
	wtParent := filepath.Dir(cleaned)
	if filepath.Base(wtParent) != "worktrees" {
		return "", "", false
	}
	common := filepath.Dir(wtParent)
	if common == "" || common == wtParent {
		return "", "", false
	}
	return common, name, true
}

func relClimbDepth(rel string) int {
	if rel == "." {
		return 0
	}
	parts := strings.Split(filepath.ToSlash(rel), "/")
	depth := 0
	for _, p := range parts {
		if p == ".." {
			depth++
		}
	}
	return depth
}

// verifyRelocationBoundary confirms that `candidateCommon` holds a valid
// worktree registry entry `<candidateCommon>/worktrees/<wtName>` whose stale
// back-pointer matches the exact relative geometry between `oldCommon` and
// `checkout`, proving both moved together within a bounded root.
func verifyRelocationBoundary(checkout, oldCommon, wtName, candidateCommon string) bool {
	commonCanon, err := safefile.ResolvePath(candidateCommon)
	if err != nil {
		return false
	}
	objInfo, err := os.Stat(filepath.Join(commonCanon, "objects"))
	if err != nil || !objInfo.IsDir() {
		return false
	}
	adminDir := filepath.Join(commonCanon, "worktrees", wtName)
	adminInfo, err := os.Lstat(adminDir)
	if err != nil || !adminInfo.IsDir() || safefile.IsReparsePoint(adminInfo) {
		return false
	}
	headInfo, err := os.Lstat(filepath.Join(adminDir, "HEAD"))
	if err != nil || !headInfo.Mode().IsRegular() {
		return false
	}
	commonPtr := filepath.Join(adminDir, "commondir")
	rawCommon, ok := readBoundedRegularFile(commonPtr, maxGitMetadataBytes)
	if !ok {
		return false
	}
	resolvedCommonTarget, ok := resolveMetadataTarget(adminDir, rawCommon)
	if !ok {
		return false
	}
	resolvedCommon, err := safefile.ResolvePath(resolvedCommonTarget)
	if err != nil || resolvedCommon != commonCanon {
		return false
	}

	backRaw, ok := readBoundedRegularFile(filepath.Join(adminDir, "gitdir"), maxGitMetadataBytes)
	if !ok {
		return false
	}
	backTrimmed := strings.TrimRight(backRaw, "\r\n")
	if backTrimmed == "" {
		return false
	}
	backPath := filepath.Clean(filepath.FromSlash(normalizeSlashes(backTrimmed)))
	if filepath.Base(backPath) != ".git" {
		return false
	}
	if !filepath.IsAbs(backPath) {
		resolvedBack, err := safefile.ResolvePath(filepath.Dir(filepath.Join(adminDir, backPath)))
		return err == nil && resolvedBack == checkout
	}
	// Stale absolute back-pointer must not point at an existing live checkout elsewhere.
	if _, statErr := os.Lstat(backPath); statErr == nil || !os.IsNotExist(statErr) {
		return false
	}
	oldCheckout := filepath.Dir(backPath)
	oldRel, err := filepath.Rel(oldCommon, oldCheckout)
	if err != nil {
		return false
	}
	newRel, err := filepath.Rel(commonCanon, checkout)
	if err != nil {
		return false
	}
	if filepath.Clean(oldRel) != filepath.Clean(newRel) {
		return false
	}
	return relClimbDepth(newRel) <= maxRelocationClimbDepth
}

func discoverCandidateCommonDirs(checkout, oldCommon, wtName string) []string {
	var candidates []string
	seen := make(map[string]struct{})
	add := func(p string) {
		if p == "" {
			return
		}
		if _, exists := seen[p]; exists {
			return
		}
		if info, err := os.Lstat(filepath.Join(p, "worktrees", wtName)); err == nil && info.IsDir() && !safefile.IsReparsePoint(info) {
			seen[p] = struct{}{}
			candidates = append(candidates, p)
		}
	}

	// 1. Check ancestors of checkout (covers nested layouts like .gitpulse/worktrees/<name>, .claude/worktrees/<name>).
	cur := checkout
	for depth := 0; depth < maxRelocationClimbDepth; depth++ {
		parent := filepath.Dir(cur)
		if parent == cur {
			break
		}
		add(filepath.Join(parent, ".git"))
		// 2. Check sibling repo matching the old primary directory name (covers sibling layouts like ../repo/.git).
		oldPrimaryName := ""
		if filepath.Base(oldCommon) == ".git" {
			oldPrimaryName = filepath.Base(filepath.Dir(oldCommon))
		} else {
			oldPrimaryName = filepath.Base(oldCommon)
		}
		if oldPrimaryName != "" && oldPrimaryName != "." && oldPrimaryName != ".." {
			if filepath.Base(oldCommon) == ".git" {
				add(filepath.Join(parent, oldPrimaryName, ".git"))
			} else {
				add(filepath.Join(parent, oldPrimaryName))
			}
		}
		cur = parent
	}
	return candidates
}

// tryRepairRelocatedWorktree runs a bounded, fail-closed `git worktree repair`
// preflight when `candPath` has a stale missing absolute `gitdir:` pointer
// belonging to a relocated repository family.
func tryRepairRelocatedWorktree(candPath, knownCommonDir string) bool {
	checkout, err := safefile.ResolvePath(candPath)
	if err != nil {
		return false
	}
	info, err := os.Stat(checkout)
	if err != nil || !info.IsDir() {
		return false
	}
	dotgit := filepath.Join(checkout, ".git")
	dotInfo, err := os.Lstat(dotgit)
	if err != nil || !dotInfo.Mode().IsRegular() || safefile.IsReparsePoint(dotInfo) {
		return false
	}
	raw, ok := readBoundedRegularFile(dotgit, maxGitMetadataBytes)
	if !ok {
		return false
	}
	targetRaw, hasPrefix := gitFilePointer(raw)
	if !hasPrefix {
		return false
	}
	oldCommon, wtName, ok := extractStaleWorktreeAdmin(targetRaw)
	if !ok {
		return false
	}
	// Only repair when the existing absolute pointer target is actually missing.
	staleTarget := filepath.Clean(filepath.FromSlash(normalizeSlashes(strings.TrimRight(targetRaw, "\r\n"))))
	if _, statErr := os.Lstat(staleTarget); statErr == nil || !os.IsNotExist(statErr) {
		return false
	}

	var commonDirs []string
	if knownCommonDir != "" {
		commonDirs = []string{knownCommonDir}
	} else {
		commonDirs = discoverCandidateCommonDirs(checkout, oldCommon, wtName)
	}

	var matchedCommon string
	for _, candCommon := range commonDirs {
		if verifyRelocationBoundary(checkout, oldCommon, wtName, candCommon) {
			matchedCommon = candCommon
			break
		}
	}
	if matchedCommon == "" {
		return false
	}

	primaryDir := matchedCommon
	if filepath.Base(matchedCommon) == ".git" {
		primaryDir = filepath.Dir(matchedCommon)
	}

	args := []string{"-C", primaryDir, "-c", "core.hooksPath=/dev/null", "worktree", "repair"}
	if gitSupportsRelativeWorktreePaths() {
		args = append(args, "--relative-paths")
	}
	args = append(args, checkout)

	ctx, cancel := context.WithTimeout(context.Background(), worktreeRepairTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "git", args...)
	proc.ConfigureGroup(cmd)
	emptyCfg := "/dev/null"
	if runtime.GOOS == "windows" {
		emptyCfg = "NUL"
	}
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL="+emptyCfg,
		"GIT_TERMINAL_PROMPT=0",
	)
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	return err == nil && !timedOut
}

// isRegisteredMember enforces bidirectional verification between the common Git
// directory and linked worktrees so a forged checkout cannot claim membership
// via a one-way commondir pointer.
func isRegisteredMember(id gitWorktreeIdentity, dotInfo os.FileInfo) bool {
	if id.gitDir == id.commonDir {
		return dotInfo.IsDir()
	}
	registry, err := safefile.ResolvePath(filepath.Join(id.commonDir, "worktrees"))
	if err != nil {
		return false
	}
	if filepath.Dir(id.gitDir) != registry {
		return false
	}
	raw, ok := readBoundedRegularFile(filepath.Join(id.gitDir, "gitdir"), maxGitMetadataBytes)
	if !ok {
		return false
	}
	named, ok := resolveMetadataTarget(id.gitDir, raw)
	if !ok || filepath.Base(named) != ".git" {
		return false
	}
	holder, err := safefile.ResolvePath(filepath.Dir(named))
	if err != nil {
		return false
	}
	return holder == id.checkout
}

// gitFilePointer is what raw, the text of a `.git` file, names. A `.git` file that
// ends in "." or ".." names no worktree; git writes none.
func gitFilePointer(raw string) (string, bool) {
	named, ok := strings.CutPrefix(raw, "gitdir: ")
	if !ok {
		return "", false
	}
	written := strings.TrimRight(normalizeSlashes(strings.TrimRight(named, "\r\n")), "/")
	last := written[strings.LastIndex(written, "/")+1:]
	return named, last != "." && last != ".."
}

func resolveMetadataTarget(base, raw string) (string, bool) {
	trimmed := strings.TrimRight(raw, "\r\n")
	if trimmed == "" {
		return "", false
	}
	for _, r := range trimmed {
		if r < 0x20 || r == 0x7f {
			return "", false
		}
	}
	p := filepath.FromSlash(normalizeSlashes(trimmed))
	if !filepath.IsAbs(p) {
		p = base + string(filepath.Separator) + p
	}
	// One that is not there is for the caller to notice; one that leads
	// elsewhere than its text says is not followed.
	if _, asWritten, ok := withoutDots(p); ok && !asWritten {
		return "", false
	}
	return filepath.Clean(p), true
}

func readBoundedRegularFile(p string, limit int64) (string, bool) {
	lstat, err := os.Lstat(p)
	if err != nil || !lstat.Mode().IsRegular() || lstat.Size() > limit {
		return "", false
	}
	f, err := os.Open(p)
	if err != nil {
		return "", false
	}
	defer f.Close()
	fstat, err := f.Stat()
	if err != nil || !fstat.Mode().IsRegular() || fstat.Size() > limit {
		return "", false
	}
	data, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil || int64(len(data)) > limit {
		return "", false
	}
	return string(data), true
}

// stepGitGlobalOption parses one global option at words[i] (after `git`) and
// returns its canonical option name, value (if it takes one), whether it took a
// value, and the index of the next word.
func stepGitGlobalOption(words []shellWord, i int) (name, value string, hasValue bool, next int) {
	opt := words[i].text
	if strings.HasPrefix(opt, "--") {
		n, v, eq := strings.Cut(opt, "=")
		if eq {
			return n, v, true, i + 1
		}
		if gitGlobalOptionsWithValue[n] && i+1 < len(words) {
			return n, words[i+1].text, true, i + 2
		}
		return n, "", false, i + 1
	}
	if (strings.HasPrefix(opt, "-C") || strings.HasPrefix(opt, "-c")) && len(opt) > 2 {
		return opt[:2], opt[2:], true, i + 1
	}
	if gitGlobalOptionsWithValue[opt] && i+1 < len(words) {
		return opt, words[i+1].text, true, i + 2
	}
	return opt, "", false, i + 1
}

// resolveGitClauseWorktree inspects global options on the git invocation at
// words[gitAt]. If no directory option escapes callerRoot's registered
// worktree family, it returns the effective working tree root (or callerRoot if
// no -C option was supplied) and escaped=false. Otherwise it returns the
// offending option name and escaped=true.
func resolveGitClauseWorktree(words []shellWord, gitAt int, callerRoot string) (effectiveRoot, escapedOpt string, escaped bool) {
	curRoot := callerRoot
	for i := gitAt + 1; i < len(words); {
		w := words[i]
		if !w.quotedHead {
			if targetNext, isRedir := redirectionPrefix(w.text); isRedir {
				i++
				if targetNext && i < len(words) {
					i++
				}
				continue
			}
		}
		if w.text == "--" || w.text == "-" || !strings.HasPrefix(w.text, "-") {
			break
		}
		name, val, hasVal, next := stepGitGlobalOption(words, i)
		i = next
		switch name {
		case "--git-dir", "--work-tree":
			return "", name, true
		case "-C":
			if !hasVal || curRoot == "" {
				return "", "-C", true
			}
			nextRoot, ok := SameRegisteredWorktree(curRoot, val)
			if !ok {
				return "", "-C", true
			}
			curRoot = nextRoot
		}
	}
	return curRoot, "", false
}

func sameWorktreePath(a, b string) bool {
	if a == "" || b == "" {
		return a == b
	}
	ra, errA := safefile.ResolvePath(a)
	rb, errB := safefile.ResolvePath(b)
	if errA == nil && errB == nil {
		return ra == rb
	}
	return filepath.Clean(a) == filepath.Clean(b)
}
