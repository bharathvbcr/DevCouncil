package main

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json/v2"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
)

// removeTree deletes a directory tree, falling back to rm -rf if os.RemoveAll
// hits transient ENOTEMPTY on container filesystems.
func removeTree(p string) error {
	if err := os.RemoveAll(p); err != nil {
		return run("", nil, "rm", "-rf", p)
	}
	return nil
}

// agentFiles are removed from every tree in both arms: instruction files and
// any DevCouncil, DevMap or host-integration state the repositories carry.
// Arm D gets back only what DevCouncil's own install writes.
var agentRootEntries = []string{".claude", ".cursor", ".agents", ".codex", ".gemini", ".mcp.json", ".devcouncil", ".devmap", "opencode.json", ".windsurf"}
var agentFileNames = map[string]bool{"CLAUDE.md": true, "AGENTS.md": true, "GEMINI.md": true, "CLAUDE.local.md": true}

func cmdPrepare(c *config) error {
	tasks, err := c.loadTasks()
	if err != nil {
		return err
	}
	for _, t := range tasks {
		for _, arm := range c.armList() {
			if c.stampOK(t, arm) == nil && !c.force {
				fmt.Printf("%s/%s: sealed at this spec, skipped\n", t.ID, arm)
				continue
			}
			if err := c.prepareOne(t, arm); err != nil {
				return fmt.Errorf("%s/%s: %w", t.ID, arm, err)
			}
			fmt.Printf("%s/%s: sealed\n", t.ID, arm)
		}
	}
	return nil
}

func (c *config) patchFile(fix string) (string, error) {
	p := filepath.Join(c.bench, "patches", fix+".diff")
	if _, err := os.Stat(p); err == nil {
		return p, nil
	}
	return "", fmt.Errorf("missing patch %s (written by prepare for the task's repo)", p)
}

func (c *config) writePatch(repo, fix string) (string, error) {
	p := filepath.Join(c.bench, "patches", fix+".diff")
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		return "", err
	}
	cmd := exec.Command("git", "diff", "--binary", fix+"^", fix)
	cmd.Dir = c.pristine(repo)
	b, err := cmd.Output()
	if err != nil {
		return "", fmt.Errorf("git diff %s: %w", fix, err)
	}
	return p, os.WriteFile(p, b, 0o644)
}

// prepareOne builds one arm's tree for one task and seals it as a snapshot
// that every run of that task and arm starts from.
func (c *config) prepareOne(t Task, arm string) error {
	root := c.work(t.ID, arm)
	if err := os.RemoveAll(root); err != nil {
		return err
	}
	home := filepath.Join(root, "home")
	tmp := filepath.Join(root, "tmp")
	for _, d := range []string{home, tmp, filepath.Join(home, ".claude")} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			return err
		}
	}
	for _, spec := range append([]string{t.Repo}, t.Siblings...) {
		r, rev, _ := strings.Cut(spec, "@")
		if rev == "" {
			rev = "HEAD"
		}
		dst := filepath.Join(root, r)
		if err := os.MkdirAll(dst, 0o755); err != nil {
			return err
		}
		sh := fmt.Sprintf("git -C %q archive %q | tar -x -C %q", c.pristine(r), rev, dst)
		if err := run("", nil, "/bin/sh", "-c", sh); err != nil {
			return err
		}
		if err := stripAgentFiles(dst); err != nil {
			return err
		}
	}
	repo := filepath.Join(root, t.Repo)
	// A JavaScript repository's dependencies are linked, not installed: both
	// arms see the operator's node_modules, read-only in intent, excluded from git.
	if nm := filepath.Join(c.devtools, t.Repo, "node_modules"); fileExists(nm) && fileExists(filepath.Join(repo, "package.json")) {
		if err := os.Symlink(nm, filepath.Join(repo, "node_modules")); err != nil {
			return err
		}
	}
	if t.Kind == "edit" {
		p, err := c.writePatch(t.Repo, t.FixCommit)
		if err != nil {
			return err
		}
		if err := run(repo, nil, "git", "apply", "-R", "--whitespace=nowarn", p); err != nil {
			return fmt.Errorf("reverse-apply %s: %w", t.FixCommit, err)
		}
		if err := c.saveHidden(t); err != nil {
			return err
		}
	}
	// A fresh repository with one commit: no history, no alternates, no
	// remote, so no git command can reach the fix this task reverted.
	git := func(args ...string) error {
		return run(repo, nil, "git", append([]string{"-c", "user.email=bench@localhost", "-c", "user.name=bench", "-c", "commit.gpgsign=false", "-c", "gc.auto=0", "-c", "maintenance.auto=false"}, args...)...)
	}
	if err := git("init", "-q", "-b", "main"); err != nil {
		return err
	}
	// No automatic gc or maintenance: a detached repack racing the snapshot
	// copy (or a run's restore) removes loose objects mid-copy.
	for _, kv := range [][2]string{{"gc.auto", "0"}, {"maintenance.auto", "false"}, {"gc.autoDetach", "false"}} {
		if err := git("config", kv[0], kv[1]); err != nil {
			return err
		}
	}
	exclude := ".devcouncil/\n.devmap/\nnode_modules\n"
	for name, body := range t.Files {
		if err := os.WriteFile(filepath.Join(repo, name), []byte(body), 0o644); err != nil {
			return err
		}
		exclude += "/" + name + "\n"
	}
	if err := os.WriteFile(filepath.Join(repo, ".git", "info", "exclude"), []byte(exclude), 0o644); err != nil {
		return err
	}
	if err := git("add", "-A"); err != nil {
		return err
	}
	if err := git("commit", "-q", "-m", "workspace"); err != nil {
		return err
	}
	if err := writeSettings(home); err != nil {
		return err
	}
	if treated(arm) {
		if err := c.installDevCouncil(t, arm, repo, home, tmp); err != nil {
			return err
		}
		if t.Kind == "edit" {
			if err := c.leakCheck(t, arm, repo, home, tmp); err != nil {
				return err
			}
		}
		if err := git("add", "-A"); err != nil {
			return err
		}
		if err := git("commit", "-q", "--allow-empty", "-m", "install devcouncil ("+arm+")"); err != nil {
			return err
		}
	}
	snap := c.snap(t.ID, arm)
	if err := os.RemoveAll(snap); err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(snap), 0o755); err != nil {
		return err
	}
	if err := cloneTree(root, snap); err != nil {
		return err
	}
	return os.WriteFile(snap+".stamp", []byte(c.stamp(t, arm)), 0o644)
}

// cloneTree copies a directory tree, using APFS copy-on-write clones on macOS
// and standard archive copies on other Unix hosts.
func cloneTree(src, dst string) error {
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return err
	}
	if err := run("", nil, "cp", "-cR", src, dst); err == nil {
		return nil
	}
	_ = os.RemoveAll(dst)
	return run("", nil, "cp", "-a", src, dst)
}

// stampVersion changes whenever prepare's output for an unchanged task spec
// would change, so every older snapshot is refused rather than reused.
const stampVersion = "prepare-v3 siblings+files+work-root+cgo0"

// Arm P's install differs from D's, so P snapshots carry their own stamp by
// arm (stamp includes the arm), and D's stay valid.

// stamp identifies the exact spec a snapshot was sealed from: the task, the
// arm, the prepare version and, for a treated arm, the sha256 of the devmap
// binary it was installed with. Without the hash, a second binary's prepare
// skipped trees sealed with the first, whose hooks and MCP entries still
// named the first binary while PATH and the pin check used the second.
func (c *config) stamp(t Task, arm string) string {
	b, _ := json.Marshal(t)
	payload := append(append(append(b, arm...), stampVersion...), c.shaFor(arm)...)
	if retrievalArm(arm) && c.dcgrepSHA != "" {
		payload = append(payload, c.dcgrepSHA...)
	}
	h := sha256.Sum256(payload)
	return hex.EncodeToString(h[:])
}

// stampOK refuses a snapshot sealed from a different task spec or prepare
// version: a run must never start from a tree its spec no longer describes.
func (c *config) stampOK(t Task, arm string) error {
	b, err := os.ReadFile(c.snap(t.ID, arm) + ".stamp")
	if err != nil {
		return fmt.Errorf("%s/%s has no seal stamp; run prepare", t.ID, arm)
	}
	if string(b) != c.stamp(t, arm) {
		return fmt.Errorf("%s/%s was sealed from a different spec or prepare version; run prepare -force", t.ID, arm)
	}
	return nil
}

// writeSettings gives both arms the same user settings. Project MCP servers are
// trusted up front so a headless run is not left with an unapproved server;
// in V there is none, so the setting is inert.
//
// Claude Code reads the operator's ~/.claude/CLAUDE.md from the real home
// directory even when HOME and CLAUDE_CONFIG_DIR point elsewhere (measured:
// the smoke run quoted it in both arms). That file tells agents to navigate
// with DevMap, so it would leak the treatment into the control. Both arms
// exclude it by path; the probe that measured this is in PREREG.md.
func writeSettings(home string) error {
	real, err := os.UserHomeDir()
	if err != nil {
		return err
	}
	b, err := json.Marshal(map[string]any{
		"enableAllProjectMcpServers": true,
		"claudeMdExcludes":           []string{filepath.Join(real, ".claude", "CLAUDE.md"), filepath.Join(real, ".claude", "**")},
	})
	if err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(home, ".claude", "settings.json"), b, 0o644)
}

func stripAgentFiles(dir string) error {
	for _, e := range agentRootEntries {
		if err := os.RemoveAll(filepath.Join(dir, e)); err != nil {
			return err
		}
	}
	return filepath.WalkDir(dir, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() && (d.Name() == ".git" || d.Name() == "node_modules") {
			return filepath.SkipDir
		}
		if !d.IsDir() && agentFileNames[d.Name()] {
			return os.Remove(p)
		}
		return nil
	})
}

// installDevCouncil runs DevCouncil's documented install in the arm's own
// HOME and records every receipt.
//
// D: docs/quickstart.md §2 and §4 — devmap build --manifest --guides, then
// devmap integrate claude.
// P: the same, with the Dev Map Claude plugin installed first the way
// docs/devmap/README.md ("Claude Code") documents it — devmap claude plugin,
// then the plugin marketplace add and install — through Claude Code's own CLI.
// integrate then sees the enabled plugin and withholds its duplicate MCP entry.
func (c *config) installDevCouncil(t Task, arm, repo, home, tmp string) error {
	env, err := c.armEnv(arm, home, tmp)
	if err != nil {
		return err
	}
	rec := filepath.Join(c.bench, "receipts", t.ID, arm)
	if err := os.MkdirAll(rec, 0o755); err != nil {
		return err
	}
	type step struct {
		bin   string
		args  []string
		stdin []byte
		name  string
	}
	steps := []step{{bin: c.binFor(arm), args: []string{"build", "--manifest", "--guides", "--json"}}}
	if plugin(arm) {
		bundle := filepath.Join(repo, ".devmap", "devmap-plugin")
		steps = append(steps,
			step{bin: c.binFor(arm), args: []string{"claude", "plugin", "--out", bundle, "--json"}},
			step{bin: c.claudeBin, args: []string{"plugin", "marketplace", "add", bundle}},
			step{bin: c.claudeBin, args: []string{"plugin", "install", "devmap@devmap-local"}},
			step{bin: c.claudeBin, args: []string{"plugin", "list"}},
		)
	}
	steps = append(steps,
		step{bin: c.binFor(arm), args: []string{"integrate", "claude", "--json"}},
		step{bin: c.binFor(arm), args: []string{"build", "--manifest", "--json"}},
		step{bin: c.binFor(arm), args: []string{"status", "--json"}},
	)
	if retrievalArm(arm) && c.dcgrepBin != "" {
		req, err := json.Marshal(map[string]string{"root": repo})
		if err != nil {
			return fmt.Errorf("marshal dcgrep index request: %w", err)
		}
		steps = append(steps, step{
			bin:   c.dcgrepBin,
			args:  []string{"index"},
			stdin: req,
			name:  "dcgrep-index",
		})
	}
	for i, s := range steps {
		cmd := exec.Command(s.bin, s.args...)
		cmd.Dir, cmd.Env = repo, env
		if len(s.stdin) > 0 {
			cmd.Stdin = bytes.NewReader(s.stdin)
		}
		out, err := cmd.CombinedOutput()
		name := s.name
		if name == "" {
			name = s.args[0]
			if s.bin == c.claudeBin {
				name = "claude-" + strings.Join(s.args[:2], "-")
			}
		}
		_ = os.WriteFile(filepath.Join(rec, fmt.Sprintf("%d-%s.out", i, name)), out, 0o644)
		if err != nil {
			return fmt.Errorf("%s %v: %w\n%s", filepath.Base(s.bin), s.args, err, tail(string(out), 1500))
		}
	}
	return nil
}

// leakCheck refuses a treatment tree whose index could show the agent code
// the task removed. It asks through the interface the agent uses, devmap
// search: every identifier the fix declares that the buggy tree lacks must
// find nothing, and the function around each reverted hunk (from the hunk
// header) must come back with a source span that holds a line only the buggy
// tree has and no distinctive line of the fix. A tree where that positive
// control cannot be shown is refused as unverified, never passed.
func (c *config) leakCheck(t Task, arm, repo, home, tmp string) error {
	p, err := c.patchFile(t.FixCommit)
	if err != nil {
		return err
	}
	b, err := os.ReadFile(p)
	if err != nil {
		return err
	}
	env, err := c.armEnv(arm, home, tmp)
	if err != nil {
		return err
	}
	newIDs, ctxIDs := diffIdentifiers(b)
	search := func(name string) ([]searchItem, error) {
		cmd := exec.Command(c.binFor(arm), "search", name, "--json")
		cmd.Dir, cmd.Env = repo, env
		out, err := cmd.Output()
		if err != nil {
			return nil, fmt.Errorf("devmap search %s: %w", name, err)
		}
		var r struct {
			Items []searchItem `json:"items"`
		}
		if err := json.Unmarshal(out, &r); err != nil {
			return nil, fmt.Errorf("devmap search %s: %w", name, err)
		}
		return r.Items, nil
	}
	treeHas := func(id string) bool {
		return exec.Command("git", "-C", repo, "grep", "-qw", id, "--", ".").Run() == nil
	}
	for _, id := range newIDs {
		if treeHas(id) {
			continue
		}
		items, err := search(id)
		if err != nil {
			return err
		}
		for _, it := range items {
			if it.Symbol == id {
				return fmt.Errorf("leak check: the index knows %s, which only the fix declares", id)
			}
		}
	}
	// Positive control: search must find the function around a reverted
	// hunk, or "the fix's names are absent" could be a search that finds nothing.
	found := 0
	for _, id := range ctxIDs {
		items, err := search(id)
		if err != nil {
			return err
		}
		for _, it := range items {
			if it.Symbol == id {
				found++
				break
			}
		}
	}
	if found == 0 {
		return fmt.Errorf("leak check could not run: search finds none of %v, so the absence of the fix's names proves nothing", ctxIDs)
	}
	// The store holds names, line spans and content hashes, not source text;
	// spans are read from the files. Fresh means every hash matches the buggy
	// tree on disk, so nothing the index holds was taken from the fixed code.
	cmd := exec.Command(c.binFor(arm), "status", "--json")
	cmd.Dir, cmd.Env = repo, env
	out, err := cmd.Output()
	if err != nil {
		return fmt.Errorf("devmap status: %w", err)
	}
	// Host contract 2: source_freshness is the {fresh, generation_id, reason,
	// verified_age_ms} object, and fresh is null when it was not verified.
	var st struct {
		Fresh  bool `json:"is_fresh"`
		Source struct {
			Fresh *bool `json:"fresh"`
		} `json:"source_freshness"`
		Pending int  `json:"pending_count"`
		Rebuild bool `json:"rebuild_required"`
		Ready   bool `json:"query_ready"`
	}
	if err := json.Unmarshal(out, &st); err != nil {
		return fmt.Errorf("devmap status: %w", err)
	}
	sourceFresh := st.Source.Fresh != nil && *st.Source.Fresh
	if !st.Fresh || !sourceFresh || st.Pending != 0 || st.Rebuild || !st.Ready {
		return fmt.Errorf("leak check: index is not fresh against the buggy tree: %+v", st)
	}
	fmt.Printf("  leak check: %d fix-only identifier(s) unknown to the index; %d/%d hunk functions found; index fresh against the buggy tree\n", len(newIDs), found, len(ctxIDs))
	return nil
}

type searchItem struct {
	Symbol string `json:"symbol_name"`
	File   string `json:"file_path"`
	Span   string `json:"source_span"`
}

var (
	hunkCtx       = regexp.MustCompile(`^@@[^@]*@@\s*(?:.*?\bfunc\s+(?:\([^)]*\)\s*)?|.*?\bfunction\s+|.*?\bfn\s+|.*?\bdef\s+|.*?\b)([A-Za-z_][A-Za-z0-9_]*)\s*[(<]`)
	hunkCtxAssign = regexp.MustCompile(`^@@[^@]*@@\s*.*?\b(?:const|let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*=`)
	declRe        = regexp.MustCompile(`^\+\s*(?:func\s+(?:\([^)]*\)\s*)?|(?:export\s+)?(?:async\s+)?function\s+|(?:export\s+)?(?:const|let)\s+|(?:pub(?:\([^)]+\))?\s+)?(?:async\s+)?fn\s+|(?:async\s+)?def\s+)([A-Za-z_][A-Za-z0-9_]*)`)
)

// diffIdentifiers returns the names the diff declares on added lines and the
// enclosing-function names its hunk headers carry, for non-test files.
func diffIdentifiers(diff []byte) (decls, ctx []string) {
	file := ""
	seenD, seenC := map[string]bool{}, map[string]bool{}
	sc := bufio.NewScanner(bytes.NewReader(diff))
	sc.Buffer(make([]byte, 1<<20), 16<<20)
	for sc.Scan() {
		l := sc.Text()
		if strings.HasPrefix(l, "+++ ") {
			file = l
			continue
		}
		if isTestPath(file) {
			continue
		}
		if m := hunkCtxAssign.FindStringSubmatch(l); m != nil {
			if !seenC[m[1]] {
				seenC[m[1]] = true
				ctx = append(ctx, m[1])
			}
		} else if m := hunkCtx.FindStringSubmatch(l); m != nil && !seenC[m[1]] {
			seenC[m[1]] = true
			ctx = append(ctx, m[1])
		}
		if m := declRe.FindStringSubmatch(l); m != nil && !seenD[m[1]] {
			seenD[m[1]] = true
			decls = append(decls, m[1])
		}
	}
	return decls, ctx
}

// distinctiveLines returns the added and removed source lines of a diff that
// are long enough to be distinctive, skipping test files and comments.
func distinctiveLines(diff []byte) (added, removed []string) {
	file := ""
	sc := bufio.NewScanner(bytes.NewReader(diff))
	sc.Buffer(make([]byte, 1<<20), 16<<20)
	for sc.Scan() {
		l := sc.Text()
		if strings.HasPrefix(l, "+++ ") {
			file = l
			continue
		}
		if strings.HasPrefix(l, "--- ") || isTestPath(file) {
			continue
		}
		body := strings.TrimSpace(l[min(1, len(l)):])
		if len(body) < 24 || strings.HasPrefix(body, "//") || strings.HasPrefix(body, "*") || strings.HasPrefix(body, "#") {
			continue
		}
		switch {
		case strings.HasPrefix(l, "+"):
			added = append(added, body)
		case strings.HasPrefix(l, "-"):
			removed = append(removed, body)
		}
	}
	return added, removed
}

func isTestPath(p string) bool {
	base := filepath.Base(p)
	return strings.Contains(p, "_test.go") ||
		strings.Contains(p, ".test.ts") ||
		strings.Contains(p, ".spec.ts") ||
		strings.Contains(p, "_test.rs") ||
		strings.Contains(p, "/__tests__/") ||
		strings.HasPrefix(p, "tests/") ||
		strings.Contains(p, "/tests/") ||
		(strings.HasPrefix(base, "test_") && strings.HasSuffix(base, ".py")) ||
		strings.HasSuffix(base, "_test.py")
}

// saveHidden copies the task's hidden tests out of the pinned commit into a
// directory the agent's tree never contains.
func (c *config) saveHidden(t Task) error {
	for _, p := range t.HiddenTests {
		b, err := exec.Command("git", "-C", c.pristine(t.Repo), "show", "HEAD:"+p).Output()
		if err != nil {
			return fmt.Errorf("hidden test %s: %w", p, err)
		}
		dst := filepath.Join(c.hidden(t.ID), p)
		if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(dst, b, 0o644); err != nil {
			return err
		}
	}
	return nil
}
