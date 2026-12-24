package verify

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// SubjectPrefix marks a subject hash computed by WorkingTreeSubject.
const SubjectPrefix = "tree-sha256:"

// BlastASTSubjectPrefix marks a blast-cone-scoped AST subject hash computed by
// BlastASTSubject. Uses only lowercase letters, digits, ':' and '-' so it
// satisfies dc.ValidSubjectHash without schema migration.
const BlastASTSubjectPrefix = "blast-ast-sha256:"

// subjectBound bounds the whole computation. Naming a working tree reads
// every file, so it is given longer than one git read.
const subjectBound = 5 * time.Minute

// maxIgnoreSource bounds the exclude files read into the subject.
const maxIgnoreSource = 1 << 20

// WorkingTreeSubject names the exact content of root's working tree, for a
// review to be bound to: "tree-sha256:" and a SHA-256 over every file verify
// would judge — its path, its kind, its executable bit and the SHA-256 of its
// bytes as they are on disk (a symlink's target text, a submodule's commit).
// When the exclude files outside the tree carry rules, a digest of them is
// appended ("tree-sha256:<digest>-x<rules>"), because they decide which files
// are in the set.
//
// Which files: the ones git would commit if every change were staged —
// tracked, untracked and deleted, minus what the ignore rules exclude and
// minus the tool state verification never judges (policy.ToolStateDirs).
// That set is git's, read through a scratch index built from HEAD's tree
// (never a copy of the person's own, whose assume-unchanged, skip-worktree
// and staged state are not the content), with core.ignorecase off so a
// case-only rename is a different set.
//
// What each file holds is not git's. Hashing what `git add` would store
// inherits every transformation it applies on the way in — line-ending
// conversion (text, eol, autocrlf), ident expansion, working-tree-encoding,
// core.fileMode, core.symlinks — each of which can make different bytes on
// disk store as the same object. So the bytes are read from disk and hashed
// here, and none of those settings decides the subject. The same content has
// the same subject whether it is committed or not, and in any checkout.
//
// The subject is an answer only when it can see everything verify judges, so
// it is refused — an error, never a subject that might match — when part of
// the content is beyond it:
//   - a gitlink (submodule or nested repository) that HEAD does not have; a
//     submodule with changes of its own; a gitlink directory populated
//     without its own repository, or whose repository's working tree is
//     elsewhere. A planted `.git` file is the first case;
//   - a tracked symlink whose target lies outside the repository, inside
//     `.git`, in tool state, or on an ignored path: the subject holds only
//     the link text;
//   - an ignored `.gitignore` in a directory that is not itself ignored: a
//     self-ignoring rules file could hide new source while the build still
//     compiles it;
//   - a sparse checkout, whose missing files would read as deletions.
//
// What the ignore rules leave out (generated files, build output) and tool
// state are not part of the subject, as they are not part of what verify's
// own gates read. Staging writes blob objects for changed files into the
// object store, unreferenced and pruned by git's ordinary gc; nothing else is
// written. Every git call goes through proc.GitSession, so the repository's
// filter drivers and fsmonitor are neutralised as for every other read here.
func WorkingTreeSubject(ctx context.Context, root string) (string, error) {
	ctx, cancel := context.WithTimeout(ctx, subjectBound)
	defer cancel()
	git, err := proc.NewGitSession(root)
	if err != nil {
		return "", err
	}
	cone, err := loadSparseCone(ctx, git, root)
	if err != nil {
		return "", err
	}
	headless, err := hasNoHead(ctx, git)
	if err != nil {
		return "", fmt.Errorf("reading HEAD: %w", err)
	}
	scratchDir, err := os.MkdirTemp("", "devcouncil-subject-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(scratchDir)
	env := []string{"GIT_INDEX_FILE=" + filepath.Join(scratchDir, "index")}
	if !headless {
		if _, err := runGitEnv(ctx, git, 1<<20, subjectBound, env, "read-tree", "HEAD"); err != nil {
			return "", fmt.Errorf("reading HEAD into a scratch index: %w", err)
		}
		if cone != nil {
			if err := markOutOfConeSkipWorktree(ctx, git, env, root, cone); err != nil {
				return "", err
			}
		}
	}
	addEnv := append([]string{"GIT_CONFIG_COUNT=1", "GIT_CONFIG_KEY_0=core.ignorecase", "GIT_CONFIG_VALUE_0=false"}, env...)
	addArgs := []string{"add"}
	if cone != nil {
		addArgs = append(addArgs, "--sparse")
	}
	addArgs = append(addArgs, "--all")
	addArgs = append(addArgs, toolStateExcludes()...)
	if _, err := runGitEnv(ctx, git, 1<<20, subjectBound, addEnv, addArgs...); err != nil {
		return "", fmt.Errorf("staging the working tree into a scratch index: %w", err)
	}
	if err := checkGitlinks(ctx, git, env, headless); err != nil {
		return "", err
	}
	if err := checkSymlinks(ctx, git, env, root, cone); err != nil {
		return "", err
	}
	if err := checkIgnoredRulesFiles(ctx, git, env); err != nil {
		return "", err
	}
	content, err := contentDigest(ctx, git, env, root, cone)
	if err != nil {
		return "", err
	}
	rules, err := excludeRulesDigest(ctx, git, root)
	if err != nil {
		return "", err
	}
	if rules != "" {
		return SubjectPrefix + content + "-x" + rules, nil
	}
	return SubjectPrefix + content, nil
}

type indexEntry struct {
	mode string
	oid  string
	path string
}

func listScratchIndex(ctx context.Context, git *proc.GitSession, env []string) ([]indexEntry, error) {
	staged, err := runGitEnv(ctx, git, gitListingLimit, subjectBound, env, "ls-files", "--stage", "-z")
	if err != nil {
		return nil, fmt.Errorf("listing the scratch index: %w", err)
	}
	var entries []indexEntry
	for _, entry := range strings.Split(string(staged), "\x00") {
		if entry == "" {
			continue
		}
		meta, p, ok := strings.Cut(entry, "\t")
		if !ok {
			return nil, fmt.Errorf("unreadable index entry %q", entry)
		}
		fields := strings.Fields(meta) // mode, object, stage
		if len(fields) != 3 {
			return nil, fmt.Errorf("unreadable index entry %q", entry)
		}
		entries = append(entries, indexEntry{
			mode: fields[0],
			oid:  fields[1],
			path: p,
		})
	}
	return entries, nil
}

// contentDigest hashes every entry of the scratch index from disk (or from git
// object storage for verified unmaterialized out-of-cone HEAD entries in a
// cone-sparse checkout): path, kind, executable bit and the SHA-256 of the
// bytes for a file; the target text for a symlink; the commit for a gitlink.
// Entries come in index order, which is byte order of path, so the digest is
// independent of how the set was produced.
func contentDigest(ctx context.Context, git *proc.GitSession, env []string, root string, cone *sparseCone) (string, error) {
	entries, err := listScratchIndex(ctx, git, env)
	if err != nil {
		return "", err
	}

	// Pre-fetch digests/targets for unmaterialized out-of-cone entries in one
	// batched `git cat-file --batch` stream so sparse checkouts never spawn per
	// file or trust the user's index.
	type unmaterializedBlob struct {
		sha256Hex string
		symlink   string
	}
	var needBlob []indexEntry
	if cone != nil {
		for _, e := range entries {
			if ToolOwned(e.path) || e.mode == "160000" {
				continue
			}
			full := filepath.Join(root, filepath.FromSlash(e.path))
			if _, statErr := os.Lstat(full); errors.Is(statErr, os.ErrNotExist) && !cone.contains(e.path) {
				needBlob = append(needBlob, e)
			}
		}
	}
	var blobDigestByOID map[string]unmaterializedBlob
	if len(needBlob) > 0 {
		blobDigestByOID = make(map[string]unmaterializedBlob, len(needBlob))
		if err := streamCatFileBlobs(ctx, git, needBlob, func(e indexEntry, r io.Reader, size int64) error {
			if e.mode == "120000" {
				if size > 64<<10 {
					return fmt.Errorf("symlink blob for %s exceeds 64 KiB (%d bytes)", e.path, size)
				}
				buf := make([]byte, size)
				if _, err := io.ReadFull(r, buf); err != nil {
					return err
				}
				blobDigestByOID[blobKey(e)] = unmaterializedBlob{symlink: string(buf)}
				return nil
			}
			bh := sha256.New()
			if _, err := io.CopyN(bh, r, size); err != nil {
				return err
			}
			blobDigestByOID[blobKey(e)] = unmaterializedBlob{sha256Hex: hex.EncodeToString(bh.Sum(nil))}
			return nil
		}); err != nil {
			return "", err
		}
	}

	h := sha256.New()
	for _, e := range entries {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		// Tool state tracked in HEAD is still in the scratch index (staging
		// excludes it only from what is added), and verification never
		// judges it.
		if ToolOwned(e.path) {
			continue
		}
		full := filepath.Join(root, filepath.FromSlash(e.path))
		switch e.mode {
		case "160000":
			fmt.Fprintf(h, "L\x00%s\x00%s\n", e.path, e.oid)
		default:
			info, err := os.Lstat(full)
			if err != nil {
				if errors.Is(err, os.ErrNotExist) && cone != nil && !cone.contains(e.path) {
					cached, ok := blobDigestByOID[blobKey(e)]
					if !ok {
						return "", fmt.Errorf("missing unmaterialized blob digest for %s (%s)", e.path, e.oid)
					}
					switch e.mode {
					case "120000":
						fmt.Fprintf(h, "S\x00%s\x00%s\n", e.path, cached.symlink)
					case "100644":
						fmt.Fprintf(h, "F\x00%s\x00-\x00%s\n", e.path, cached.sha256Hex)
					case "100755":
						fmt.Fprintf(h, "F\x00%s\x00x\x00%s\n", e.path, cached.sha256Hex)
					default:
						return "", fmt.Errorf("unsupported index mode %s on unmaterialized path %s", e.mode, e.path)
					}
					continue
				}
				return "", fmt.Errorf("%s changed while it was being named: %w", e.path, err)
			}
			switch {
			case info.Mode()&os.ModeSymlink != 0:
				target, err := os.Readlink(full)
				if err != nil {
					return "", fmt.Errorf("%s: %w", e.path, err)
				}
				fmt.Fprintf(h, "S\x00%s\x00%s\n", e.path, target)
			case info.Mode().IsRegular():
				sum, err := fileSHA256(full)
				if err != nil {
					return "", fmt.Errorf("%s: %w", e.path, err)
				}
				exec := "-"
				if info.Mode().Perm()&0o111 != 0 {
					exec = "x"
				}
				fmt.Fprintf(h, "F\x00%s\x00%s\x00%s\n", e.path, exec, sum)
			default:
				return "", fmt.Errorf("%s is neither a file nor a symlink on disk (%s)", e.path, info.Mode().Type())
			}
		}
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func fileSHA256(p string) (string, error) {
	f, err := os.Open(p)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// checkGitlinks refuses a tree with a gitlink HEAD does not have, or with a
// submodule that has changes of its own.
func checkGitlinks(ctx context.Context, git *proc.GitSession, env []string, headless bool) error {
	staged, err := runGitEnv(ctx, git, gitListingLimit, subjectBound, env, "ls-files", "--stage", "-z")
	if err != nil {
		return fmt.Errorf("listing the scratch index: %w", err)
	}
	links := gitlinkPaths(staged, func(entry string) (string, string, bool) {
		// "<mode> <object> <stage>\t<path>"
		meta, p, ok := strings.Cut(entry, "\t")
		mode, _, _ := strings.Cut(meta, " ")
		return mode, p, ok
	})
	if len(links) == 0 {
		return nil
	}
	known := map[string]bool{}
	if !headless {
		head, err := runGit(ctx, git, gitListingLimit, "ls-tree", "-r", "-z", "HEAD")
		if err != nil {
			return fmt.Errorf("listing HEAD's gitlinks: %w", err)
		}
		for _, p := range gitlinkPaths(head, func(entry string) (string, string, bool) {
			// "<mode> <type> <object>\t<path>"
			meta, p, ok := strings.Cut(entry, "\t")
			mode, _, _ := strings.Cut(meta, " ")
			return mode, p, ok
		}) {
			known[p] = true
		}
	}
	var unknown []string
	for _, p := range links {
		if !known[p] {
			unknown = append(unknown, p)
		}
	}
	if len(unknown) > 0 {
		return fmt.Errorf("%s is a nested repository or gitlink HEAD does not have, so its files are not in "+
			"the tree and a change to them could not be seen", strings.Join(unknown, ", "))
	}
	// Each gitlink is asked directly, whether or not .gitmodules names it, and
	// for untracked files too: the tree records a gitlink only as the commit
	// it is checked out at, so anything else in it is invisible to the
	// subject. (proc.DirtySubmodules is not enough: it trusts .gitmodules and
	// reports only tracked changes.)
	var dirty []string
	for _, p := range links {
		changed, err := gitlinkHasChanges(ctx, filepath.Join(git.Root(), filepath.FromSlash(p)))
		if err != nil {
			return fmt.Errorf("reading the state of %s: %w", p, err)
		}
		if changed {
			dirty = append(dirty, p)
		}
	}
	if len(dirty) > 0 {
		return fmt.Errorf("submodule %s has changes of its own (tracked or untracked), which the tree "+
			"records only as a commit and so cannot name", strings.Join(dirty, ", "))
	}
	return nil
}

// gitlinkHasChanges reports whether the repository checked out at dir has any
// change of its own, untracked files included. A gitlink with nothing checked
// out (an uninitialised submodule: an empty directory, or none) has no
// content to hide.
func gitlinkHasChanges(ctx context.Context, dir string) (bool, error) {
	entries, err := os.ReadDir(dir)
	if errors.Is(err, os.ErrNotExist) || (err == nil && len(entries) == 0) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	// A populated gitlink directory must be its own repository's working
	// tree. Without a `.git`, git would answer for the enclosing repository;
	// with one whose working tree is elsewhere (core.worktree, a decoy
	// gitfile), the status would describe other files.
	if _, err := os.Lstat(filepath.Join(dir, ".git")); err != nil {
		return false, fmt.Errorf("the directory holds files but no repository of its own, so its content " +
			"is neither in the tree nor in a submodule")
	}
	sub, err := proc.NewGitSession(dir)
	if err != nil {
		return false, err
	}
	top, err := runGit(ctx, sub, 1<<12, "rev-parse", "--show-toplevel")
	if err != nil {
		return false, err
	}
	realDir, err := filepath.EvalSymlinks(dir)
	if err != nil {
		return false, err
	}
	realTop, err := filepath.EvalSymlinks(strings.TrimSpace(string(top)))
	if err != nil || realTop != realDir {
		return false, fmt.Errorf("its repository's working tree is %s, not this directory", strings.TrimSpace(string(top)))
	}
	out, err := runGit(ctx, sub, gitListingLimit, "status", "--porcelain=v1", "-z",
		"--untracked-files=all", "--ignore-submodules=none")
	if err != nil {
		return false, err
	}
	return len(out) > 0, nil
}

// checkSymlinks refuses a tree holding a symlink whose target's content the
// tree does not hold: one that resolves outside the repository, into tool
// state, or onto an ignored path. The tree records a symlink only as its
// target text, so a change to that content would not move the subject.
//
// Crucially, lexical and staged-symlink resolution runs BEFORE EvalSymlinks so
// a dangling symlink escaping the repository (`../../outside/missing`),
// pointing into `.git` or tool state, or targeting a not-yet-materialized
// ignored directory (`build/missing.go`) is refused rather than skipped on
// os.ErrNotExist.
func checkSymlinks(ctx context.Context, git *proc.GitSession, env []string, root string, cone *sparseCone) error {
	entries, err := listScratchIndex(ctx, git, env)
	if err != nil {
		return err
	}
	realRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		return err
	}

	stagedSet := make(map[string]bool, len(entries))
	var symEntries []indexEntry
	var unmatSyms []indexEntry
	for _, e := range entries {
		if !ToolOwned(e.path) {
			stagedSet[e.path] = true
		}
		if e.mode == "120000" {
			symEntries = append(symEntries, e)
			full := filepath.Join(root, filepath.FromSlash(e.path))
			if _, statErr := os.Lstat(full); errors.Is(statErr, os.ErrNotExist) && cone != nil && !cone.contains(e.path) {
				unmatSyms = append(unmatSyms, e)
			}
		}
	}
	if len(symEntries) == 0 {
		return nil
	}

	rawTargets := make(map[string]string, len(symEntries))
	if len(unmatSyms) > 0 {
		// streamCatFileBlobs reads each distinct blob once, so the callback fires
		// for one path per (oid, mode) key. Paths that share a blob share its
		// target text, and every one of them is checked, not only the first.
		targetByKey := make(map[string]string, len(unmatSyms))
		if err := streamCatFileBlobs(ctx, git, unmatSyms, func(e indexEntry, r io.Reader, size int64) error {
			if size > 64<<10 {
				return fmt.Errorf("symlink blob for %s exceeds 64 KiB (%d bytes)", e.path, size)
			}
			buf := make([]byte, size)
			if _, err := io.ReadFull(r, buf); err != nil {
				return err
			}
			targetByKey[blobKey(e)] = string(buf)
			return nil
		}); err != nil {
			return err
		}
		for _, e := range unmatSyms {
			if t, ok := targetByKey[blobKey(e)]; ok {
				rawTargets[e.path] = t
			}
		}
	}
	for _, e := range symEntries {
		if _, ok := rawTargets[e.path]; ok {
			continue
		}
		full := filepath.Join(root, filepath.FromSlash(e.path))
		t, err := os.Readlink(full)
		if err != nil {
			return fmt.Errorf("%s: %w", e.path, err)
		}
		rawTargets[e.path] = t
	}

	var inside []string
	seenCheckIgnore := make(map[string]bool)
	addIgnoreCheck := func(p string) {
		if p == "" || p == "." {
			return
		}
		if !seenCheckIgnore[p] {
			seenCheckIgnore[p] = true
			inside = append(inside, p)
		}
	}

	for _, e := range symEntries {
		p := e.path
		lexRel, err := resolveSymlinkLexical(p, rawTargets[p], realRoot, rawTargets)
		if err != nil {
			return err
		}
		if err := validateRepoRelativeSymlinkTarget(p, lexRel); err != nil {
			return err
		}

		link := filepath.Join(root, filepath.FromSlash(p))
		target, evalErr := filepath.EvalSymlinks(link)
		switch {
		case evalErr == nil:
			rel, err := filepath.Rel(realRoot, target)
			if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
				return fmt.Errorf("%s is a symlink to %s, outside the repository, whose content the tree cannot name", p, target)
			}
			rel = filepath.ToSlash(rel)
			if err := validateRepoRelativeSymlinkTarget(p, rel); err != nil {
				return err
			}
			addIgnoreCheck(rel)

		case errors.Is(evalErr, os.ErrNotExist):
			// If the symlink points outside the sparse cone and is not tracked in
			// the scratch index, refuse: out-of-cone `.gitignore` rules are not
			// materialized on disk and an untracked out-of-cone target is not in
			// the tree. This is stricter than a full checkout on purpose: an
			// in-tree directory symlink and a dangling symlink are refused here
			// because their targets are not tracked in HEAD, and a refusal
			// fails closed where guessing would not.
			if cone != nil && !cone.contains(lexRel) && !stagedSet[lexRel] {
				return fmt.Errorf(
					"%s is a symlink to %s outside the sparse-checkout cone and not tracked in HEAD",
					p, lexRel,
				)
			}
			if !stagedSet[lexRel] {
				addIgnoreCheck(lexRel)
				// Also test ancestor directory prefixes with trailing "/" so
				// directory-only rules like `build/` catch `build/missing.go`
				// before `build/` exists on disk.
				for dir := path.Dir(lexRel); dir != "." && dir != "" && dir != "/"; dir = path.Dir(dir) {
					addIgnoreCheck(dir + "/")
				}
			}

		default:
			return fmt.Errorf("%s: %w", p, evalErr)
		}
	}

	if len(inside) == 0 {
		return nil
	}
	res, err := git.Run(ctx, gitListingLimit, append([]string{"check-ignore", "--no-index", "--"}, inside...)...)
	if err != nil && res.ExitCode != 1 {
		return fmt.Errorf("checking symlink targets: %w", err)
	}
	if ignored := strings.Fields(string(res.Stdout)); len(ignored) > 0 {
		return fmt.Errorf("a tracked symlink points at %s, which is ignored, so its content is not in the tree",
			strings.Join(ignored, ", "))
	}
	return nil
}

func validateRepoRelativeSymlinkTarget(linkPath, rel string) error {
	if rel == ".git" || strings.HasPrefix(rel, ".git/") || strings.Contains(rel, "/.git/") ||
		strings.HasSuffix(rel, "/.git") {
		return fmt.Errorf("%s is a symlink into a repository's .git directory (%s), which the tree leaves out", linkPath, rel)
	}
	if ToolOwned(rel) {
		return fmt.Errorf("%s is a symlink into tool state (%s), which the tree leaves out", linkPath, rel)
	}
	return nil
}

func resolveSymlinkLexical(
	linkPath string,
	rawTarget string,
	realRoot string,
	stagedSymlinks map[string]string,
) (string, error) {
	const maxSymlinkHops = 40
	curLink := linkPath
	curTarget := rawTarget
	for hops := 0; ; {
		if curTarget == "" {
			return "", fmt.Errorf("%s has an empty symlink target", linkPath)
		}
		if filepath.IsAbs(curTarget) || strings.HasPrefix(curTarget, "/") {
			cleaned := evalExistingAncestor(filepath.Clean(curTarget))
			rel, err := filepath.Rel(realRoot, cleaned)
			if err != nil || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
				return "", fmt.Errorf(
					"%s is a symlink to %s, outside the repository, whose content the tree cannot name",
					linkPath, curTarget,
				)
			}
			curTarget = filepath.ToSlash(rel)
			curLink = ""
		}

		var parts []string
		if curLink != "" {
			if base := path.Dir(curLink); base != "." && base != "" {
				parts = strings.Split(base, "/")
			}
		}

		segs := strings.Split(filepath.ToSlash(curTarget), "/")
		chained := false
		for idx, seg := range segs {
			switch seg {
			case "", ".":
				continue
			case "..":
				if len(parts) == 0 {
					return "", fmt.Errorf(
						"%s is a symlink (%s) escaping outside the repository, whose content the tree cannot name",
						linkPath, rawTarget,
					)
				}
				parts = parts[:len(parts)-1]
			case ".git":
				return "", fmt.Errorf(
					"%s is a symlink into a repository's .git directory (%s), which the tree leaves out",
					linkPath, rawTarget,
				)
			default:
				parts = append(parts, seg)
				candidate := strings.Join(parts, "/")
				if nextTarget, isSym := stagedSymlinks[candidate]; isSym {
					hops++
					if hops > maxSymlinkHops {
						return "", fmt.Errorf("%s exceeds maximum symlink hop depth (%d)", linkPath, maxSymlinkHops)
					}
					rest := strings.Join(segs[idx+1:], "/")
					if rest != "" {
						curTarget = strings.TrimRight(filepath.ToSlash(nextTarget), "/") + "/" + rest
					} else {
						curTarget = nextTarget
					}
					curLink = candidate
					chained = true
				}
			}
			if chained {
				break
			}
		}
		if !chained {
			if len(parts) == 0 {
				return ".", nil
			}
			return strings.Join(parts, "/"), nil
		}
	}
}

func evalExistingAncestor(absPath string) string {
	cur := absPath
	var tail []string
	for {
		if resolved, err := filepath.EvalSymlinks(cur); err == nil {
			for i := len(tail) - 1; i >= 0; i-- {
				resolved = filepath.Join(resolved, tail[i])
			}
			return filepath.Clean(resolved)
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return filepath.Clean(absPath)
		}
		tail = append(tail, filepath.Base(cur))
		cur = parent
	}
}

func gitlinkPaths(listing []byte, split func(string) (mode, p string, ok bool)) []string {
	var out []string
	for _, entry := range strings.Split(string(listing), "\x00") {
		if mode, p, ok := split(entry); ok && mode == "160000" {
			out = append(out, p)
		}
	}
	return out
}

// checkIgnoredRulesFiles refuses a tree in which a `.gitignore` is itself
// ignored while its directory is not: such a file can hide new source from
// the tree, and nothing in the tree records that it did. Read through the
// scratch index, so one staged in the person's own index is still "other".
func checkIgnoredRulesFiles(ctx context.Context, git *proc.GitSession, env []string) error {
	ignored, err := runGitEnv(ctx, git, gitListingLimit, subjectBound, env, "ls-files", "--others", "--ignored",
		"--exclude-standard", "-z", "--", ":(glob,icase)**/.gitignore")
	if err != nil {
		return fmt.Errorf("listing ignored rules files: %w", err)
	}
	var dirs []string
	for _, p := range strings.Split(string(ignored), "\x00") {
		if p == "" {
			continue
		}
		dir := path.Dir(p)
		if dir == "." {
			// The root's own .gitignore, ignored: nothing above it to cover it.
			return fmt.Errorf("%s ignores itself, so the rules it adds are not in the tree", p)
		}
		dirs = append(dirs, dir+"/")
	}
	if len(dirs) == 0 {
		return nil
	}
	// check-ignore exits 1 when none of the paths is ignored, which is an
	// answer, not a failure.
	res, err := git.Run(ctx, gitListingLimit, append([]string{"check-ignore", "--no-index", "--"}, dirs...)...)
	if err != nil && res.ExitCode != 1 {
		return fmt.Errorf("checking ignored rules files: %w", err)
	}
	if res.Truncated {
		return fmt.Errorf("checking ignored rules files: %w", ErrGitOutputTruncated)
	}
	covered := map[string]bool{}
	for _, line := range strings.Split(string(res.Stdout), "\n") {
		covered[strings.TrimSpace(line)] = true
	}
	var exposed []string
	for _, dir := range dirs {
		if !covered[dir] {
			exposed = append(exposed, dir+".gitignore")
		}
	}
	if len(exposed) > 0 {
		sort.Strings(exposed)
		return fmt.Errorf("%s is ignored while its directory is not, so the rules it adds could hide files "+
			"the tree does not show", strings.Join(exposed, ", "))
	}
	return nil
}

// excludeRulesDigest is a digest of the effective rules in every exclude file
// outside the tree — .git/info/exclude, and the excludes file git actually
// uses: core.excludesFile from any scope (includes followed), or the XDG
// default when it is unset — or "" when they hold none. Comments and blank
// lines are not rules.
//
// The user-level file is included although it lies outside the repository:
// an agent whose allowlist admits `git *` can point core.excludesFile
// anywhere with `git config --global`, and rules outside the tree decide what
// the tree leaves out. The cost is that the same tree can have a different
// subject on two machines with different excludes; a review is recorded and
// verified on the machine that runs both.
func excludeRulesDigest(ctx context.Context, git *proc.GitSession, root string) (string, error) {
	var sources []string
	if out, err := runGit(ctx, git, 1<<12, "rev-parse", "--git-path", "info/exclude"); err == nil {
		p := strings.TrimSpace(string(out))
		if !filepath.IsAbs(p) {
			p = filepath.Join(root, p)
		}
		sources = append(sources, p)
	} else {
		return "", fmt.Errorf("locating info/exclude: %w", err)
	}
	// Exit 1 is "unset", an answer; anything else is a failure to read.
	res, err := git.Run(ctx, 1<<12, "config", "--includes", "--path", "core.excludesFile")
	switch {
	case err == nil:
		if p := strings.TrimSpace(string(res.Stdout)); p != "" {
			sources = append(sources, p)
		}
	case res.ExitCode == 1:
		if p := defaultExcludesFile(); p != "" {
			sources = append(sources, p)
		}
	default:
		return "", fmt.Errorf("reading core.excludesFile: %w", err)
	}
	h := sha256.New()
	rules := 0
	for _, src := range sources {
		body, err := readSmall(src, maxIgnoreSource)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return "", fmt.Errorf("reading exclude rules %s: %w", src, err)
		}
		fmt.Fprintf(h, "%s\x00", src)
		for _, line := range bytes.Split(body, []byte("\n")) {
			line = bytes.TrimRight(line, "\r")
			if len(bytes.TrimSpace(line)) == 0 || line[0] == '#' {
				continue
			}
			rules++
			h.Write(line)
			h.Write([]byte{0})
		}
	}
	if rules == 0 {
		return "", nil
	}
	return hex.EncodeToString(h.Sum(nil))[:16], nil
}

// defaultExcludesFile is the excludes file git reads when core.excludesFile is
// unset: $XDG_CONFIG_HOME/git/ignore, or ~/.config/git/ignore.
func defaultExcludesFile() string {
	if xdg := os.Getenv("XDG_CONFIG_HOME"); xdg != "" {
		return filepath.Join(xdg, "git", "ignore")
	}
	if home, err := os.UserHomeDir(); err == nil {
		return filepath.Join(home, ".config", "git", "ignore")
	}
	return ""
}

func readSmall(p string, limit int64) ([]byte, error) {
	f, err := os.Open(p)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	body, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil {
		return nil, err
	}
	if int64(len(body)) > limit {
		return nil, fmt.Errorf("over %d bytes", limit)
	}
	return body, nil
}

// BlastASTSubject computes a blast-cone-scoped AST subject hash
// ("blast-ast-sha256:<hex>" or "blast-ast-sha256:<hex>-x<rules>") over:
//   - changed symbols' declaration_hash and BodySignature.exact,
//   - 1-hop devmap blast caller/callee cone symbol signatures,
//   - raw SHA-256 byte digests for non-AST or non-comment unattributed changed files, and
//   - excludeRulesDigest.
//
// It fails closed (returning a non-nil error so callers fall back to
// WorkingTreeSubject) whenever the devmap client is nil, the index is missing
// or stale, devmap blast reports Unavailable or was cut to fit a byte budget,
// any non-comment Unattributed range cannot be hashed from disk, or AST
// extraction is incomplete.
func BlastASTSubject(ctx context.Context, root string, baseRef string, dm *devmap.Client) (string, error) {
	if dm == nil {
		return "", errors.New("devmap client unavailable for blast AST subject")
	}
	if !HasDevMapIndex(root) {
		return "", errors.New("devmap index absent for blast AST subject")
	}

	ctx, cancel := context.WithTimeout(ctx, subjectBound)
	defer cancel()

	status, err := dm.Status(ctx)
	if err != nil {
		return "", fmt.Errorf("devmap status failed: %w", err)
	}
	if status == nil || !status.IsFresh || !status.QueryReady || status.DegradedReason != nil {
		return "", errors.New("devmap index is stale or not query-ready")
	}

	git, err := proc.NewGitSession(root)
	if err != nil {
		return "", err
	}
	resolvedBase := strings.TrimSpace(baseRef)
	if resolvedBase == "" {
		resolvedBase, err = resolveBlastBaseRef(ctx, git)
		if err != nil {
			return "", err
		}
	}

	blast, err := dm.Blast(ctx, resolvedBase)
	if err != nil {
		return "", fmt.Errorf("devmap blast failed: %w", err)
	}
	if blast == nil {
		return "", errors.New("devmap blast returned nil")
	}
	if blast.Truncation != nil {
		// The hash would cover only the part of the cone that was kept.
		return "", errors.New("devmap cut the blast answer to fit a byte budget (result_truncation)")
	}
	if len(blast.Unavailable) > 0 {
		return "", fmt.Errorf("devmap blast reported %d unavailable coverage gap(s)", len(blast.Unavailable))
	}

	// Collect non-comment unattributed files that must be hashed by raw bytes.
	unattributedRawPaths := make(map[string]struct{})
	for _, u := range blast.Unattributed {
		if u.Reason == "outside_every_symbol" && (u.NonSymbolKind == "comment" || u.NonSymbolKind == "whitespace") {
			continue
		}
		if u.Reason == "basis_mismatch" || u.Reason == "content_unavailable" || strings.TrimSpace(u.Path) == "" {
			return "", fmt.Errorf("devmap blast unattributed fail-closed (%s: %s)", u.Reason, u.Path)
		}
		unattributedRawPaths[u.Path] = struct{}{}
	}

	// Collect 1-hop caller/callee cone symbols and files.
	type coneKey struct {
		path string
		name string
	}
	coneSet := make(map[coneKey]struct{})
	extraFileSet := make(map[string]struct{})
	for _, imp := range blast.Impacted {
		if imp.Distance != 1 {
			continue
		}
		if strings.TrimSpace(imp.FilePath) == "" || strings.TrimSpace(imp.QualifiedName) == "" {
			return "", errors.New("devmap blast 1-hop impacted symbol missing path or name")
		}
		coneSet[coneKey{path: imp.FilePath, name: imp.QualifiedName}] = struct{}{}
		extraFileSet[imp.FilePath] = struct{}{}
	}

	// Also query 1-hop callees for seeds when within neighbor batch limit.
	if len(blast.Seeds) > 0 && len(blast.Seeds) <= devMapMaxNeighborBatch {
		seedTargets := make([]string, 0, len(blast.Seeds))
		for _, s := range blast.Seeds {
			if s.QualifiedName != "" {
				seedTargets = append(seedTargets, s.QualifiedName)
			}
		}
		if len(seedTargets) > 0 {
			if neigh, nErr := dm.Neighbors(ctx, 1, seedTargets...); nErr == nil {
				for _, entry := range neigh.Items {
					for _, dep := range entry.Callees.Items {
						if dep.TargetFile != "" && dep.TargetSymbol != "" {
							coneSet[coneKey{path: dep.TargetFile, name: dep.TargetSymbol}] = struct{}{}
							extraFileSet[dep.TargetFile] = struct{}{}
						}
					}
				}
			}
		}
	}

	extraFiles := make([]string, 0, len(extraFileSet))
	for p := range extraFileSet {
		extraFiles = append(extraFiles, p)
	}
	sort.Strings(extraFiles)

	fp, err := dm.WorkingTreeDiffFingerprint(ctx, resolvedBase, extraFiles)
	if err != nil {
		return "", fmt.Errorf("devmap diff-fingerprint failed: %w", err)
	}
	if fp == nil || !fp.Complete {
		return "", errors.New("devmap diff-fingerprint incomplete or degraded")
	}
	if len(fp.Symbols) == 0 && len(fp.ChangedFiles) == 0 {
		return "", errors.New("devmap diff-fingerprint found no changed files or symbols")
	}

	// Index extracted symbols for 1-hop cone verification.
	sigIndex := make(map[coneKey]devmap.SymbolSignatureEntry, len(fp.ExtraSymbols)+len(fp.Symbols))
	for _, es := range fp.ExtraSymbols {
		sigIndex[coneKey{path: es.Path, name: es.QualifiedName}] = es
	}
	for _, cs := range fp.Symbols {
		if _, exists := sigIndex[coneKey{path: cs.Path, name: cs.QualifiedName}]; !exists {
			sigIndex[coneKey{path: cs.Path, name: cs.QualifiedName}] = devmap.SymbolSignatureEntry{
				Path:            cs.Path,
				QualifiedName:   cs.QualifiedName,
				Kind:            cs.Kind,
				DeclarationHash: cs.AfterDeclarationHash,
				Body:            cs.AfterBody,
				SourceSHA256:    cs.AfterSourceSHA256,
			}
		}
	}

	h := sha256.New()
	h.Write([]byte("blast-ast-v1\x00"))

	// 1. Changed symbols' declaration_hash and BodySignature.exact (or source hash for tiny bodies).
	syms := append([]devmap.DiffSymbolFingerprint(nil), fp.Symbols...)
	sort.Slice(syms, func(i, j int) bool {
		if syms[i].Path != syms[j].Path {
			return syms[i].Path < syms[j].Path
		}
		if syms[i].QualifiedName != syms[j].QualifiedName {
			return syms[i].QualifiedName < syms[j].QualifiedName
		}
		return syms[i].ChangeKind < syms[j].ChangeKind
	})
	var buf [8]byte
	for _, s := range syms {
		h.Write([]byte("changed\x00"))
		h.Write([]byte(s.Path))
		h.Write([]byte{0})
		h.Write([]byte(s.QualifiedName))
		h.Write([]byte{0})
		h.Write([]byte(s.Kind))
		h.Write([]byte{0})
		h.Write([]byte(s.ChangeKind))
		h.Write([]byte{0})
		var decl uint64
		if s.AfterDeclarationHash != nil {
			decl = *s.AfterDeclarationHash
		}
		binary.LittleEndian.PutUint64(buf[:], decl)
		h.Write(buf[:])
		var exact uint64
		if s.AfterBody != nil {
			exact = s.AfterBody.Exact
		}
		binary.LittleEndian.PutUint64(buf[:], exact)
		h.Write(buf[:])
		if s.AfterBody == nil {
			if s.ChangeKind != "removed" && s.AfterSourceSHA256 == "" {
				return "", fmt.Errorf("changed symbol %s:%s lacks both body signature and source digest", s.Path, s.QualifiedName)
			}
			h.Write([]byte(s.AfterSourceSHA256))
			h.Write([]byte{0})
		}
	}

	// 2. 1-hop blast cone caller/callee signatures.
	coneKeys := make([]coneKey, 0, len(coneSet))
	for k := range coneSet {
		coneKeys = append(coneKeys, k)
	}
	sort.Slice(coneKeys, func(i, j int) bool {
		if coneKeys[i].path != coneKeys[j].path {
			return coneKeys[i].path < coneKeys[j].path
		}
		return coneKeys[i].name < coneKeys[j].name
	})
	for _, k := range coneKeys {
		entry, ok := sigIndex[k]
		if !ok {
			return "", fmt.Errorf("1-hop blast cone symbol %s:%s could not be extracted", k.path, k.name)
		}
		h.Write([]byte("cone\x00"))
		h.Write([]byte(entry.Path))
		h.Write([]byte{0})
		h.Write([]byte(entry.QualifiedName))
		h.Write([]byte{0})
		var decl uint64
		if entry.DeclarationHash != nil {
			decl = *entry.DeclarationHash
		}
		binary.LittleEndian.PutUint64(buf[:], decl)
		h.Write(buf[:])
		var exact uint64
		if entry.Body != nil {
			exact = entry.Body.Exact
		}
		binary.LittleEndian.PutUint64(buf[:], exact)
		h.Write(buf[:])
		if entry.Body == nil {
			if entry.SourceSHA256 == "" {
				return "", fmt.Errorf("1-hop blast cone symbol %s:%s lacks both body signature and source digest", k.path, k.name)
			}
			h.Write([]byte(entry.SourceSHA256))
			h.Write([]byte{0})
		}
	}

	// 3. Raw byte digests for non-AST changed files and non-comment unattributed files.
	rawDigests := make(map[string]string)
	for _, f := range fp.ChangedFiles {
		if !f.IsASTParsed || f.Status == "deleted" {
			if f.RawSHA256 == "" {
				return "", fmt.Errorf("non-AST changed file %s missing raw digest", f.Path)
			}
			rawDigests[f.Path] = f.Status + ":" + f.RawSHA256
		}
	}
	for p := range unattributedRawPaths {
		if _, exists := rawDigests[p]; exists {
			continue
		}
		full := filepath.Join(root, filepath.FromSlash(p))
		data, readErr := os.ReadFile(full)
		if readErr != nil {
			if errors.Is(readErr, os.ErrNotExist) {
				rawDigests[p] = "deleted:deleted"
				continue
			}
			return "", fmt.Errorf("reading unattributed file %s: %w", p, readErr)
		}
		sum := sha256.Sum256(data)
		rawDigests[p] = "raw:" + hex.EncodeToString(sum[:])
	}
	rawPaths := make([]string, 0, len(rawDigests))
	for p := range rawDigests {
		rawPaths = append(rawPaths, p)
	}
	sort.Strings(rawPaths)
	for _, p := range rawPaths {
		h.Write([]byte("raw\x00"))
		h.Write([]byte(p))
		h.Write([]byte{0})
		h.Write([]byte(rawDigests[p]))
		h.Write([]byte{0})
	}

	// 4. Exclude rules digest (matches WorkingTreeSubject).
	rules, err := excludeRulesDigest(ctx, git, root)
	if err != nil {
		return "", err
	}

	digest := hex.EncodeToString(h.Sum(nil))
	if rules != "" {
		return BlastASTSubjectPrefix + digest + "-x" + rules, nil
	}
	return BlastASTSubjectPrefix + digest, nil
}

func resolveBlastBaseRef(ctx context.Context, git *proc.GitSession) (string, error) {
	headBytes, err := runGit(ctx, git, 1<<10, "rev-parse", "--verify", "HEAD")
	if err != nil {
		return "", fmt.Errorf("resolving HEAD for blast AST subject: %w", err)
	}
	headSHA := strings.TrimSpace(string(headBytes))

	for _, candidate := range []string{"main", "master", "origin/main", "origin/master"} {
		out, mbErr := runGit(ctx, git, 1<<10, "merge-base", candidate, "HEAD")
		if mbErr != nil {
			continue
		}
		mb := strings.TrimSpace(string(out))
		if mb != "" && mb != headSHA {
			return mb, nil
		}
	}

	parentOut, pErr := runGit(ctx, git, 1<<10, "rev-parse", "--verify", "HEAD~1")
	if pErr == nil {
		if parent := strings.TrimSpace(string(parentOut)); parent != "" {
			return parent, nil
		}
	}
	return "", errors.New("could not resolve base revision for blast AST subject")
}
