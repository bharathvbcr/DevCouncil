package gatescfg

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"syscall"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// WorkbenchDBKey is the config key naming the database the host reads its tasks
// from. Tasks are workbench items, and leases, gaps, evidence and runs live in
// the same file, so this is the whole store.
const WorkbenchDBKey = "workbench.db"

// WorkbenchStateDirEnv is the operator-level environment variable that places
// per-repository DevCouncil SQLite state on an external directory (such as a
// persistent volume mount in an ephemeral VM) instead of `<repo>/.devcouncil/`.
const WorkbenchStateDirEnv = "DEVCOUNCIL_STATE_DIR"

// WorkbenchDB says which database the host reads and where that was decided.
type WorkbenchDB struct {
	// Path is the absolute path of the database file.
	Path string `json:"path"`
	// Origin is OriginDefault (no key), OriginConfig, or OriginEnv.
	Origin     string `json:"origin"`
	ConfigPath string `json:"config_path"`
}

// DefaultWorkbenchDB is where a repository keeps its store.
func DefaultWorkbenchDB(root string) string {
	return filepath.Join(root, ".devcouncil", "state.sqlite")
}

// ResolveWorkbenchDB resolves the database the host opens.
//
// When the operator sets `DEVCOUNCIL_STATE_DIR` to an absolute, non-symlink
// directory, the database is placed deterministically at
// `<DEVCOUNCIL_STATE_DIR>/<repo-hash>/state.sqlite` with OriginEnv. Symlinks on
// the state directory, parent directories, or database file are rejected.
//
// Otherwise it reads `workbench.db` from `.devcouncil/config.yaml`. The host
// reads only a repo-local store: the key exists so a repository can name
// another file, but the file must be inside the repository's `.devcouncil/`
// directory — never GitPulse's profile database, never anything an operator's
// typo or a hostile config could point at. Items reach this store by being
// synced into it (see docs/quickstart.md), so the host and the board are never
// two writers on one SQLite file.
//
// A config that is present but unreadable, a value that leaves `.devcouncil/`,
// a path through a symlink, or a database file that is itself a symlink is an
// error: there is no fallback to the default, because quietly reading a
// different store than the one configured is the failure this check exists for.
func ResolveWorkbenchDB(root string) (WorkbenchDB, error) {
	configPath := filepath.Join(root, ".devcouncil", "config.yaml")
	if rawEnv := strings.TrimSpace(os.Getenv(WorkbenchStateDirEnv)); rawEnv != "" {
		return resolveEnvWorkbenchDB(root, configPath, rawEnv)
	}
	out := WorkbenchDB{Path: DefaultWorkbenchDB(root), Origin: OriginDefault, ConfigPath: configPath}
	f, err := flags.OpenRegular(configPath)
	if err != nil {
		if os.IsNotExist(err) {
			return out, checkRepoLocal(root, out.Path)
		}
		return out, fmt.Errorf("%s: %w", configPath, err)
	}
	defer func() { _ = f.Close() }()
	layer, err := flags.ParseConfigLayer(f)
	if err != nil {
		return out, fmt.Errorf("%s: %w", configPath, err)
	}
	if _, scalar := layer.Values["workbench"]; scalar {
		if line, ok := layer.Lines["workbench"]; ok {
			return out, fmt.Errorf("%s:%d: workbench must be a mapping with a db key, not a scalar or empty section", configPath, line)
		}
		return out, fmt.Errorf("%s: workbench must be a mapping with a db key, not a scalar", configPath)
	}
	if line, listed := layer.Lists["workbench"]; listed {
		return out, fmt.Errorf("%s:%d: workbench must be a mapping with a db key, not a block list", configPath, line)
	}
	if line, listed := layer.Lists[WorkbenchDBKey]; listed {
		return out, fmt.Errorf("%s:%d: %s must be a file path, not a block list", configPath, line, WorkbenchDBKey)
	}
	var unknown []string
	seenUnknown := map[string]struct{}{}
	recordUnknown := func(k string, line int) {
		if _, dup := seenUnknown[k]; dup {
			return
		}
		seenUnknown[k] = struct{}{}
		if line > 0 {
			unknown = append(unknown, fmt.Sprintf("%s (line %d)", k, line))
		} else {
			unknown = append(unknown, k)
		}
	}
	for k := range layer.Values {
		if strings.HasPrefix(k, "workbench.") && k != WorkbenchDBKey {
			recordUnknown(k, layer.Lines[k])
		}
	}
	for k, line := range layer.Lines {
		if strings.HasPrefix(k, "workbench.") && k != WorkbenchDBKey {
			recordUnknown(k, line)
		}
	}
	for k, line := range layer.Lists {
		if strings.HasPrefix(k, "workbench.") && k != WorkbenchDBKey {
			recordUnknown(k, line)
		}
	}
	if len(unknown) > 0 {
		sort.Strings(unknown)
		return out, fmt.Errorf("%s: unknown workbench config key(s): %s (allowed: %s)", configPath, strings.Join(unknown, ", "), WorkbenchDBKey)
	}
	raw, set := layer.Values[WorkbenchDBKey]
	line, hasLine := layer.Lines[WorkbenchDBKey]
	if !set && !hasLine {
		return out, checkRepoLocal(root, out.Path)
	}
	raw = strings.TrimSpace(raw)
	if raw == "" {
		if hasLine {
			return out, fmt.Errorf("%s:%d: %s must not be empty", configPath, line, WorkbenchDBKey)
		}
		return out, fmt.Errorf("%s: %s must not be empty", configPath, WorkbenchDBKey)
	}
	if strings.ContainsAny(raw, "\x00$~") {
		return out, fmt.Errorf("%s: %s %q contains a character that is never expanded (NUL, $ or ~); name a path inside .devcouncil/", configPath, WorkbenchDBKey, raw)
	}
	path := raw
	if !filepath.IsAbs(path) {
		path = filepath.Join(root, path)
	}
	out.Path, out.Origin = filepath.Clean(path), OriginConfig
	if err := checkRepoLocal(root, out.Path); err != nil {
		return out, fmt.Errorf("%s: %s: %w", configPath, WorkbenchDBKey, err)
	}
	return out, nil
}

// checkRepoLocal refuses a database path that is not a plain file inside
// `<root>/.devcouncil/`, resolved through symlinks so a link cannot lead out.
func checkRepoLocal(root, path string) error {
	dir := filepath.Join(root, ".devcouncil")
	path = filepath.Clean(path)
	if err := lexicallyInside(dir, path); err != nil {
		return err
	}
	dirInfo, err := os.Lstat(dir)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			// Nothing to resolve yet; the lexical check is all there is.
			return nil
		}
		return err
	}
	if safefile.IsReparsePoint(dirInfo) {
		return fmt.Errorf("%q is a symlink; the store must be inside a real %s directory", dir, dir)
	}
	if !dirInfo.IsDir() {
		return fmt.Errorf("%q is not a directory", dir)
	}
	realDir, err := safefile.ResolvePath(dir)
	if err != nil {
		return err
	}
	parent, err := resolveExistingParent(dir, filepath.Dir(path))
	if err != nil {
		return err
	}
	if err := lexicallyInside(realDir, filepath.Join(parent, filepath.Base(path))); err != nil {
		return fmt.Errorf("%q resolves outside %s through a symlink", path, dir)
	}
	info, err := os.Lstat(path)
	if err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	if safefile.IsReparsePoint(info) {
		return fmt.Errorf("%q is a symlink; the store must be a regular file inside %s", path, dir)
	}
	if info.IsDir() {
		return fmt.Errorf("%q is a directory, not a database file", path)
	}
	return nil
}

func isMissingPathErr(err error) bool {
	return errors.Is(err, fs.ErrNotExist) || errors.Is(err, syscall.ENOTDIR)
}

func resolveExistingParent(dir, parentDir string) (string, error) {
	cur := parentDir
	rest := ""
	for steps := 0; steps < 256; steps++ {
		fi, lerr := os.Lstat(cur)
		if lerr == nil {
			if safefile.IsReparsePoint(fi) {
				return "", fmt.Errorf("%q resolves through a symlink at %q", parentDir, cur)
			}
			if !fi.IsDir() {
				return "", fmt.Errorf("%q has non-directory ancestor %q", parentDir, cur)
			}
			if err := checkNoSymlinkAncestors(dir, cur); err != nil {
				return "", err
			}
			resolved, err := safefile.ResolvePath(cur)
			if err != nil {
				return "", err
			}
			if rest == "" {
				return resolved, nil
			}
			return filepath.Join(resolved, rest), nil
		}
		if !isMissingPathErr(lerr) {
			return "", lerr
		}
		if cur == dir {
			return "", lerr
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return "", lerr
		}
		if rest == "" {
			rest = filepath.Base(cur)
		} else {
			rest = filepath.Join(filepath.Base(cur), rest)
		}
		cur = parent
	}
	return "", fmt.Errorf("path depth limit exceeded while resolving %q", parentDir)
}

func checkNoSymlinkAncestors(dir, cur string) error {
	for steps := 0; steps < 256; steps++ {
		if cur == dir {
			return nil
		}
		fi, err := os.Lstat(cur)
		if err != nil {
			return err
		}
		if safefile.IsReparsePoint(fi) {
			return fmt.Errorf("%q is a symlink; the store must not traverse symlinks inside %s", cur, dir)
		}
		if !fi.IsDir() {
			return fmt.Errorf("%q is not a directory", cur)
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return fmt.Errorf("%q is not inside %s", cur, dir)
		}
		cur = parent
	}
	return fmt.Errorf("path depth limit exceeded while checking ancestors of %q", cur)
}

func lexicallyInside(dir, path string) error {
	rel, err := filepath.Rel(dir, path)
	if err != nil || rel == "." || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return fmt.Errorf("%q is not inside %s; the host reads only a repo-local store", path, dir)
	}
	return nil
}

func resolveEnvWorkbenchDB(root, configPath, rawEnv string) (WorkbenchDB, error) {
	out := WorkbenchDB{Origin: OriginEnv, ConfigPath: configPath}
	if strings.ContainsRune(rawEnv, 0) {
		return out, fmt.Errorf("%s contains NUL byte", WorkbenchStateDirEnv)
	}
	if !filepath.IsAbs(rawEnv) {
		return out, fmt.Errorf("%s %q must be an absolute directory path", WorkbenchStateDirEnv, rawEnv)
	}
	stateDir := filepath.Clean(rawEnv)
	repoKey := repoStateHash(root)
	dbPath := filepath.Join(stateDir, repoKey, "state.sqlite")
	out.Path = dbPath
	if err := checkEnvStateDir(stateDir, dbPath); err != nil {
		return out, fmt.Errorf("%s: %w", WorkbenchStateDirEnv, err)
	}
	return out, nil
}

func repoStateHash(root string) string {
	canonical := filepath.Clean(root)
	if abs, err := filepath.Abs(canonical); err == nil {
		canonical = abs
	}
	if resolved, err := safefile.ResolvePath(canonical); err == nil {
		canonical = resolved
	}
	sum := sha256.Sum256([]byte(canonical))
	return hex.EncodeToString(sum[:8])
}

// checkEnvStateDir verifies that the operator-configured state directory, its
// per-repo parent directory, and the target database file do not traverse or
// terminate in symlinks.
func checkEnvStateDir(stateDir, dbPath string) error {
	dbPath = filepath.Clean(dbPath)
	if err := lexicallyInside(stateDir, dbPath); err != nil {
		return err
	}
	dirInfo, err := os.Lstat(stateDir)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return checkMissingEnvStateDir(stateDir)
		}
		return err
	}
	if safefile.IsReparsePoint(dirInfo) {
		return fmt.Errorf("%q is a symlink; %s must be a real directory", stateDir, WorkbenchStateDirEnv)
	}
	if !dirInfo.IsDir() {
		return fmt.Errorf("%q is not a directory", stateDir)
	}
	if err := checkEnvStateDirAncestors(stateDir, filepath.Dir(stateDir)); err != nil {
		return err
	}
	realDir, err := safefile.ResolvePath(stateDir)
	if err != nil {
		return err
	}
	parent, err := resolveExistingParent(stateDir, filepath.Dir(dbPath))
	if err != nil {
		return err
	}
	if err := lexicallyInside(realDir, filepath.Join(parent, filepath.Base(dbPath))); err != nil {
		return fmt.Errorf("%q resolves outside %s through a symlink", dbPath, stateDir)
	}
	info, err := os.Lstat(dbPath)
	if err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	if safefile.IsReparsePoint(info) {
		return fmt.Errorf("%q is a symlink; the store must be a regular file inside %s", dbPath, stateDir)
	}
	if info.IsDir() {
		return fmt.Errorf("%q is a directory, not a database file", dbPath)
	}
	return nil
}

const maxEnvStateDirWalkSteps = 256

// checkMissingEnvStateDir walks upward from a nonexistent DEVCOUNCIL_STATE_DIR
// to its deepest existing ancestor and verifies that neither that ancestor nor
// any intermediate non-root ancestor above it traverses a user-created symlink
// or non-directory.
func checkMissingEnvStateDir(stateDir string) error {
	cur := filepath.Dir(stateDir)
	for steps := 0; steps < maxEnvStateDirWalkSteps; steps++ {
		fi, err := os.Lstat(cur)
		if err == nil {
			if safefile.IsReparsePoint(fi) {
				if isCanonicalOSRootAlias(cur) {
					resolved, rerr := safefile.ResolvePath(cur)
					if rerr != nil {
						return rerr
					}
					rfi, serr := os.Stat(resolved)
					if serr != nil {
						return serr
					}
					if !rfi.IsDir() {
						return fmt.Errorf("%q has non-directory ancestor %q", stateDir, cur)
					}
					return nil
				}
				return fmt.Errorf("%q resolves through a symlink at %q; %s must not traverse symlinks", stateDir, cur, WorkbenchStateDirEnv)
			}
			if !fi.IsDir() {
				return fmt.Errorf("%q has non-directory ancestor %q", stateDir, cur)
			}
			return checkEnvStateDirAncestors(stateDir, filepath.Dir(cur))
		}
		if errors.Is(err, syscall.ENOTDIR) {
			return fmt.Errorf("%q has non-directory ancestor: %w", stateDir, err)
		}
		if !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return err
		}
		cur = parent
	}
	return fmt.Errorf("path depth limit exceeded while checking ancestors of %q", stateDir)
}

// checkEnvStateDirAncestors verifies that intermediate non-root ancestors
// starting at start are real directories and not user-created symlinks, while
// permitting canonical OS root aliases (such as /var or /tmp on macOS).
func checkEnvStateDirAncestors(stateDir, start string) error {
	cur := start
	for steps := 0; steps < maxEnvStateDirWalkSteps; steps++ {
		parent := filepath.Dir(cur)
		if parent == cur {
			return nil
		}
		fi, err := os.Lstat(cur)
		if err != nil {
			return err
		}
		if safefile.IsReparsePoint(fi) {
			if !isCanonicalOSRootAlias(cur) {
				return fmt.Errorf("%q resolves through a symlink at %q; %s must not traverse symlinks", stateDir, cur, WorkbenchStateDirEnv)
			}
		} else if !fi.IsDir() {
			return fmt.Errorf("%q has non-directory ancestor %q", stateDir, cur)
		}
		cur = parent
	}
	return fmt.Errorf("path depth limit exceeded while checking ancestors of %q", stateDir)
}

// isCanonicalOSRootAlias reports whether path is a well-known platform root
// symlink (e.g., macOS /var -> private/var, /tmp -> private/tmp, /etc -> private/etc).
func isCanonicalOSRootAlias(path string) bool {
	if runtime.GOOS != "darwin" {
		return false
	}
	cleaned := filepath.Clean(path)
	switch cleaned {
	case "/var", "/tmp", "/etc":
		target, err := os.Readlink(cleaned)
		if err != nil {
			return false
		}
		expected := "private" + cleaned
		return target == expected || target == "/"+expected
	default:
		return false
	}
}
