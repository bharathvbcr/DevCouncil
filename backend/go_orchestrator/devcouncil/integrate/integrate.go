package integrate

import (
	"bytes"
	"context"
	"crypto/rand"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/agents"
)

// Mode is apply / check / dry-run.
type Mode string

const (
	ModeApply  Mode = "apply"
	ModeCheck  Mode = "check"
	ModeDryRun Mode = "dry-run"
)

// Host integration is owned by `devmap integrate`.
//
// The host list, each host's project document and its shape, DevMap's own
// entry, the `devcouncil` server entry, guides, Cursor rules, and skills are
// all written by the Rust integrator (`rust/devmap-cli/src/integrate.rs`).
// This package passes the `devcouncil` server entry over `--servers-stdin` and
// safely retires any legacy owned `.cursor/rules/devcouncil.mdc` left behind
// by older releases.
//
// What stays here is what only DevCouncil knows: which names it retired and
// why, what its own server runs, legacy `.cursor/rules/devcouncil.mdc`
// retirement/removal, and — for Antigravity only — the embedded agent library
// it hands to `devmap agents install` before the MCP document. DevMap remains
// the only writer of `.agents/`.

// Names this command used to accept, and what to do instead.
//
// Kept as data rather than deleted outright: a user who has run
// `integrate gemini` before deserves to be told where it went, not that their
// spelling is invalid. Removing a host from *installation* also says nothing
// about *cleanup* — `Uninstall` still knows `.gemini/settings.json`, because a
// registration already on disk must stay removable after the adapter that
// wrote it is gone.
var retiredHosts = map[string]string{
	"gemini": "Gemini CLI was replaced upstream by Antigravity; " +
		"use `integrate antigravity`. Existing `.gemini/settings.json` hooks are " +
		"still removed by `dev hook disable --client gemini`.",
	"aider": "Aider exposes no MCP server, so there is nothing for `integrate` " +
		"to write. Run Aider against the repository directly; it reaches the " +
		"index through the `devmap` CLI rather than MCP.",
}

// Options for Integrate.
type Options struct {
	Root      string
	Host      string
	Mode      Mode
	DevmapBin string // explicit devmap; used or refused, never replaced
	SelfBin   string // path to this devcouncil binary
	// DevmapCommand is the devmap path written into host MCP entries. Empty
	// leaves the choice to devmap, which names itself. It is written, never
	// run, so it must be absolute but need not exist yet.
	DevmapCommand string
	// RetireDuplicates forwards `--retire-duplicates` to `devmap integrate`.
	RetireDuplicates bool
}

// Receipt records what was written or would be written.
type Receipt struct {
	HookEntries    map[string]int    `json:"hook_entries,omitempty"` // managed entries found before cleanup
	Backups        map[string]string `json:"backups,omitempty"`      // original relative path -> recoverable backup
	Host           string            `json:"host"`
	Mode           string            `json:"mode"`
	Files          map[string]string `json:"files"` // path -> wrote|unchanged|would_write|drift|not_ours|linked|needs_attention|unknown:<disposition>
	SkillsWithheld string            `json:"skills_withheld,omitempty"`
	Spawned        []string          `json:"spawned,omitempty"`
	Notes          []string          `json:"notes,omitempty"`
}

// Drifted lists, sorted, the files a check found missing or different. A file
// is current only when it is "unchanged" (or not ours to manage, or a link to a
// sibling guide that is handled as that guide): any other
// word is a state that --apply would change, and a state this command does not
// recognise must not read as current.
func (r *Receipt) Drifted() []string {
	var files []string
	for path, state := range r.Files {
		if state != "unchanged" && state != "not_ours" && state != "linked" {
			files = append(files, path)
		}
	}
	slices.Sort(files)
	return files
}

// legacyCursorRule is the last wording `devcouncil integrate cursor` wrote to
// `.cursor/rules/devcouncil.mdc` before Cursor rule generation consolidated
// into `devmap integrate cursor`. Kept only so migration retirement and legacy
// `--remove` can distinguish an unmodified copy from one the user edited
// (which is backed up beside itself before deletion).
const legacyCursorRule = `---
description: DevCouncil navigation, and the task loop when you want it
alwaysApply: true
---

# DevCouncil

Navigate with DevMap before reading or grepping: ` + "`devmap_explore`" + `, ` + "`devmap_search`" + `, ` + "`devmap_ask_evidence`" + ` (a behaviour whose name you do not know: files, source and tests in one answer), ` + "`devmap_impact`" + `, ` + "`devmap_trace`" + `, ` + "`devmap_neighbors`" + `, ` + "`devmap_dead_symbols`" + `, ` + "`devmap_affected_tests`" + `, ` + "`devmap_blast`" + `, ` + "`devmap_suspects`" + ` — or the matching ` + "`devmap`" + ` CLI commands. On shared MCP servers (including ` + "`devmap_*`" + `, ` + "`devcouncil_*`" + `, and ` + "`waylode_codeintel_*`" + `), always pass ` + "`repo_path`" + ` (the absolute repository root) and check ` + "`repository.root`" + ` in the envelope before trusting the answer. Run impact analysis before editing a symbol, and read ` + "`truncated`" + ` / ` + "`total`" + ` on every envelope before treating a list as complete. When DevMap cannot answer, record a gap with ` + "`devmap gap-record --tool <tool> --gap-id <id> --reason <why>`" + ` rather than switching to another index. It appends to ` + "`.devcouncil/codeintel/sessions/gaps.jsonl`" + `; go through the command rather than writing that file, because the state directory is protected.

` + "`.devcouncil/repo_map.json`" + ` is the file-level index (subsystems, entry_points, boundary_surfaces, critical_files).

## Product stack

DevCouncil is **components and modules** (` + "`devmap`" + `, ` + "`dcstore`" + `, ` + "`dcverify`" + `, ` + "`dcgrep`" + `, and this host). **Manvi** wraps them into a coding-agent harness. Host apps such as **Waylode** (formerly GitPulse) use Manvi for policy, workbench and agent hosting, and DevCouncil components for code intelligence and related analysis. Take only the modules an app needs; update them independently.

## Tasks and gates are opt-in

DevCouncil host hooks are retired, so **interactive Shell and Write need no task lease**. Do not claim "Shell is gated", and do not check out a task in order to run a command. Use the ` + "`devcouncil_*`" + ` MCP tools when you actually want task state, scope or verification — and prefer them over guessing it. When one of them errors or times out, ` + "`dev tool call <same name> --args '<same JSON>'`" + ` answers it from the shell with the same text; say that you fell back. A host that uses MCP policy must honor its results. The ` + "`--write-gate`" + ` flag has been removed rather than kept as a refusal, and ` + "`integrations.<host>.write_gate`" + ` is no longer read: both named a pre-tool-use write gate that only the retired hooks ever installed. A copy left in an existing ` + "`config.yaml`" + ` is inert.

Engineering skills live under ` + "`.cursor/skills/`" + ` and ` + "`.claude/skills/`" + ` (` + "`devcouncil skills scaffold`" + `).
`

// Run configures one host.
//
// `devmap integrate <host> --servers-stdin` validates the host, writes every
// host document — DevMap's entry and DevCouncil's — and reports per file. A
// host it refuses is refused before anything is written, here included. No
// devmap to run is a refusal too: the documents are DevMap's to write, so a
// receipt without it would describe an installation that did not happen.
func Run(opts Options) (*Receipt, error) {
	root, err := filepath.Abs(opts.Root)
	if err != nil {
		return nil, err
	}
	host := strings.ToLower(opts.Host)
	if err := checkHost(host); err != nil {
		return nil, err
	}
	mode := opts.Mode
	if mode == "" {
		mode = ModeCheck
	}
	installMode, err := mode.install()
	if err != nil {
		return nil, err
	}
	selfBin := opts.SelfBin
	if selfBin == "" {
		if selfBin, err = os.Executable(); err != nil {
			return nil, fmt.Errorf("cannot name this devcouncil binary for the MCP entry: %w", err)
		}
	}
	if err := validateSelfBin(selfBin); err != nil {
		return nil, err
	}
	if opts.DevmapCommand != "" && !filepath.IsAbs(opts.DevmapCommand) {
		return nil, fmt.Errorf("the devmap command %q is relative; a host launches it from "+
			"its own directory, so it must be an absolute path", opts.DevmapCommand)
	}
	// PATH discovery refuses any candidate inside the repository: running
	// repository content is what that refusal prevents. An explicit binary
	// stays an operator's choice, used or refused.
	runnable, err := devmap.ResolveOutside(opts.DevmapBin, root)
	if err != nil {
		return nil, fmt.Errorf("%w; host documents, guides and skills are written by "+
			"`devmap integrate`, so nothing was configured", err)
	}
	client := devmap.New(runnable, root)
	receipt := &Receipt{Host: host, Mode: string(mode), Files: map[string]string{}}

	// Agents go in before the MCP document. An older devmap that rejects
	// --agents-stdin then leaves the host document unmoved, and the error
	// names the flag. Other hosts do not spawn this command.
	if host == "antigravity" {
		library, loadErr := agents.Load()
		if loadErr != nil {
			return nil, loadErr
		}
		agentFiles := make([]devmap.AgentFile, len(library.Agents))
		for i, file := range library.Agents {
			agentFiles[i] = devmap.AgentFile{Name: file.Name, Content: string(file.Content)}
		}
		ruleFiles := make([]devmap.AgentFile, len(library.Rules))
		for i, file := range library.Rules {
			ruleFiles[i] = devmap.AgentFile{Name: file.Name, Content: string(file.Content)}
		}
		agentsReport, agentsErr := client.InstallAgents(context.Background(), agentFiles, ruleFiles, installMode)
		if agentsErr != nil {
			// No receipt: the installer reported nothing this command could
			// vouch for. A check that could not run is not a tree that differs.
			return nil, agentsErr
		}
		receipt.Spawned = append(receipt.Spawned, fmt.Sprintf("devmap agents install --agents-stdin (%s)", mode))
		foldAgents(receipt, root, mode, agentsReport)
	}

	report, err := client.IntegrateWithOptions(context.Background(), host, installMode,
		[]devmap.Server{devcouncilServer(selfBin)}, devmap.IntegrateOptions{
			Command:          opts.DevmapCommand,
			RetireDuplicates: opts.RetireDuplicates,
		})
	if err != nil {
		// Agents that landed stay landed. The receipt names them; the error
		// is the MCP install that did not. An empty receipt still reads as
		// "nothing happened", so a host that never got that far returns none.
		if len(receipt.Spawned) > 0 {
			return receipt, err
		}
		return nil, err
	}
	receipt.Spawned = append(receipt.Spawned, fmt.Sprintf("devmap integrate %s --servers-stdin (%s)", host, mode))
	foldReport(receipt, root, mode, report)

	// Every host config is repository content, and a tracked symlink in
	// `.cursor/` would otherwise aim the rule's read or write outside the
	// checkout. Everything below goes through this root and the package's
	// no-follow helpers, the containment `integrate uninstall` has always used.
	repo, err := os.OpenRoot(root)
	if err != nil {
		return receipt, err
	}
	defer func() { _ = repo.Close() }()
	if host == "cursor" {
		if cursorScopedReplacementsReady(repo, receipt) {
			if err := retireLegacyCursorRule(repo, mode, receipt); err != nil {
				return receipt, err
			}
		} else if err := retainLegacyCursorRulePendingUpgrade(repo, receipt); err != nil {
			return receipt, err
		}
	}
	if mode == ModeApply {
		if err := recordReceipt(repo, host, receipt); err != nil {
			return receipt, fmt.Errorf("the apply succeeded but its receipt could not be recorded, "+
				"so `integrate %s --remove` will refuse: %w", host, err)
		}
	}
	return receipt, nil
}

// devcouncilServer is DevCouncil's own MCP entry: this binary by absolute
// path, so a host runs the build that configured it rather than whichever
// wins on PATH. Tracked host configs omit DEVCOUNCIL_PROJECT_ROOT and Cwd
// so entries can be shared across git worktrees without pinning to one
// checkout; `devcouncil mcp` resolves the repository from the host's working
// directory when DEVCOUNCIL_PROJECT_ROOT is unset, and all devcouncil_*
// tools accept an optional per-call repo_path (alias: root).
func devcouncilServer(selfBin string) devmap.Server {
	return devmap.Server{
		Name:    "devcouncil",
		Command: selfBin,
		Args:    []string{"mcp"},
	}
}

// validateSelfBin ensures the binary registered for `devcouncil mcp` is an
// absolute path and never the temporary `dcinstall` bootstrap executable.
func validateSelfBin(selfBin string) error {
	if !filepath.IsAbs(selfBin) {
		return fmt.Errorf("the devcouncil command %q is relative; a host launches it from "+
			"its own directory, so it must be an absolute path", selfBin)
	}
	base := selfBin
	if i := strings.LastIndexAny(base, `/\`); i >= 0 {
		base = base[i+1:]
	}
	if strings.TrimSuffix(strings.ToLower(base), ".exe") == "dcinstall" {
		return fmt.Errorf("cannot register %q as the devcouncil MCP server: dcinstall is a bootstrap installer and cannot serve `devcouncil mcp`", selfBin)
	}
	return nil
}

const codexConfigRel = ".codex/config.toml"

// CheckCodexRegistration inspects `.devcouncil-integrate-codex.json` and
// `.codex/config.toml` in read-only mode. When Codex integration is present,
// it checks `[mcp_servers.devcouncil]` via `devmap integrate codex --scope
// project --check` and returns any parse errors, refusals, or drift without
// modifying any files.
func CheckCodexRegistration(root, selfBin, devmapBin string) []string {
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return []string{"codex integration: " + err.Error()}
	}
	repo, err := os.OpenRoot(absRoot)
	if err != nil {
		return []string{"codex integration: " + err.Error()}
	}
	defer func() { _ = repo.Close() }()

	var problems []string
	receipt, receiptErr := readAppliedReceipt(repo, "codex")
	if receiptErr != nil {
		problems = append(problems, "codex integration: "+receiptErr.Error())
	}
	configBytes, _, configErr := readHookFile(repo, codexConfigRel)
	if configErr != nil && !errors.Is(configErr, fs.ErrNotExist) {
		problems = append(problems, fmt.Sprintf("codex integration: %s: %v", codexConfigRel, configErr))
		return problems
	}

	hasReceipt := receipt != nil || receiptErr != nil
	hasConfig := configErr == nil
	// Without an apply receipt, a missing or user-owned `.codex/config.toml`
	// that does not mention `devcouncil` is not integrated with DevCouncil.
	if !hasReceipt && (!hasConfig || !bytes.Contains(configBytes, []byte("devcouncil"))) {
		return nil
	}

	if selfBin == "" {
		if selfBin, err = os.Executable(); err != nil {
			problems = append(problems, "codex integration: cannot name this devcouncil binary: "+err.Error())
			return problems
		}
	}
	runnable, err := devmap.ResolveOutside(devmapBin, absRoot)
	if err != nil {
		problems = append(problems, "codex integration: cannot check "+codexConfigRel+": "+err.Error())
		return problems
	}
	report, err := devmap.New(runnable, absRoot).IntegrateProject(
		context.Background(),
		"codex",
		devmap.InstallCheck,
		[]devmap.Server{devcouncilServer(selfBin)},
		"",
	)
	if err != nil {
		problems = append(problems, "codex integration: "+err.Error())
		return problems
	}

	for _, asset := range report.Servers {
		if devmap.RelativeTo(absRoot, asset.Path) == codexConfigRel && asset.Changed {
			problems = append(problems, fmt.Sprintf(
				"codex integration: %s: [mcp_servers.devcouncil] drifted (%s); run `devcouncil integrate codex --apply`",
				codexConfigRel, asset.Note,
			))
		}
	}
	return problems
}

func (m Mode) install() (devmap.InstallMode, error) {
	switch m {
	case ModeApply:
		return devmap.InstallApply, nil
	case ModeCheck:
		return devmap.InstallCheck, nil
	case ModeDryRun:
		return devmap.InstallDryRun, nil
	}
	return "", fmt.Errorf("unknown mode %q", m)
}

// foldReport records DevMap's per-file outcomes in the receipt, in this
// command's vocabulary, with paths inside the repository made relative.
func foldReport(receipt *Receipt, root string, mode Mode, report *devmap.IntegrateReport) {
	action := func(changed bool) string {
		if !changed {
			return "unchanged"
		}
		switch mode {
		case ModeApply:
			return "wrote"
		case ModeDryRun:
			return "would_write"
		}
		return "drift"
	}
	rel := func(p string) string { return devmap.RelativeTo(root, p) }
	for _, guide := range report.Guides {
		switch guide.Disposition {
		case "not_ours":
			receipt.Files[rel(guide.Path)] = "not_ours"
		case "unchanged":
			receipt.Files[rel(guide.Path)] = "unchanged"
		case "linked":
			// A link to its sibling guide (CLAUDE.md -> AGENTS.md), handled
			// as that sibling: current whenever the sibling is.
			receipt.Files[rel(guide.Path)] = "linked"
		case "created", "updated", "adopted":
			receipt.Files[rel(guide.Path)] = action(true)
		case "malformed_block", "refused":
			// DevMap left the file alone and a person must act: neither
			// written nor current.
			receipt.Files[rel(guide.Path)] = "needs_attention"
		default:
			// A disposition this host does not know is reported as such,
			// never as a write: Drifted reads it as not current.
			receipt.Files[rel(guide.Path)] = "unknown:" + guide.Disposition
		}
	}
	for _, written := range report.SkillsWritten {
		receipt.Files[rel(written)] = action(true)
	}
	for _, differing := range report.SkillsDiffering {
		receipt.Files[rel(differing)] = action(true)
	}
	for _, retired := range report.SkillsRetired {
		receipt.Files[rel(retired)] = action(true)
	}
	for _, dup := range report.SkillsDuplicate {
		receipt.Files[rel(dup)] = "needs_attention"
	}
	if report.SkillsWithheld != "" {
		receipt.SkillsWithheld = rel(report.SkillsWithheld)
	}
	for _, group := range [][]devmap.Asset{report.GlobalMCP, report.ProjectMCP, report.Hooks, report.Servers} {
		for _, asset := range group {
			key := rel(asset.Path)
			if asset.NeedsAttention {
				receipt.Files[key] = "needs_attention"
				continue
			}
			// One file can carry two entries (DevMap's and ours); a change to
			// either is a change to the file, but never hide a needs_attention
			// verdict on the same file.
			if receipt.Files[key] == "needs_attention" {
				continue
			}
			if receipt.Files[key] == "" || asset.Changed {
				receipt.Files[key] = action(asset.Changed)
			}
		}
	}
	// A foreign file devmap kept is not current: the asset it would write is
	// missing, which an "unchanged" record (Changed is false) would hide.
	for _, kept := range report.KeptForeign {
		receipt.Files[rel(kept)] = "needs_attention"
	}
	receipt.Notes = append(receipt.Notes, report.Notes...)
}

// foldAgents records the agent installer's paths in the same vocabulary as
// foldReport. A check that agrees marks every managed path, and the receipt,
// unchanged. A path that differs is drift, would_write, or wrote.
func foldAgents(receipt *Receipt, root string, mode Mode, report *devmap.AgentsReport) {
	if report == nil {
		return
	}
	rel := func(p string) string { return devmap.RelativeTo(root, p) }
	for _, p := range report.Written {
		receipt.Files[rel(p)] = installAction(mode, true)
	}
	for _, p := range report.Differing {
		key := rel(p)
		if receipt.Files[key] == "" {
			receipt.Files[key] = installAction(mode, true)
		}
	}
	if report.CheckOK {
		for _, p := range report.Managed {
			key := rel(p)
			if receipt.Files[key] == "" {
				receipt.Files[key] = "unchanged"
			}
		}
		if report.Receipt != "" {
			key := rel(report.Receipt)
			if receipt.Files[key] == "" {
				receipt.Files[key] = "unchanged"
			}
		}
	}
}

func installAction(mode Mode, changed bool) string {
	if !changed {
		return "unchanged"
	}
	switch mode {
	case ModeApply:
		return "wrote"
	case ModeDryRun:
		return "would_write"
	}
	return "drift"
}

// checkHost refuses an empty or retired name with its explanation. Every other
// name goes to `devmap integrate`, which owns the list and refuses the rest
// with it.
func checkHost(host string) error {
	if host == "" {
		return errors.New("no host given; `devmap integrate --help` lists the hosts")
	}
	if reason, retired := retiredHosts[host]; retired {
		return fmt.Errorf("host %q is no longer configured here: %s", host, reason)
	}
	return nil
}

const (
	cursorRuleRel              = ".cursor/rules/devcouncil.mdc"
	cursorWorkflowRuleRel      = ".cursor/rules/devmap-workflow.mdc"
	cursorDevcouncilTasksRel   = ".cursor/rules/devcouncil-tasks.mdc"
)

// cursorScopedReplacementsReady reports whether devmap installed or already
// keeps current both scoped Cursor replacement rules (`devmap-workflow.mdc` and
// `devcouncil-tasks.mdc`). An older devmap binary accepts `--servers-stdin`
// without emitting those rules; retiring `.cursor/rules/devcouncil.mdc` before
// they exist would leave Cursor without DevCouncil task guidance.
func cursorScopedReplacementsReady(repo *os.Root, receipt *Receipt) bool {
	for _, rel := range []string{cursorWorkflowRuleRel, cursorDevcouncilTasksRel} {
		switch receipt.Files[rel] {
		case "wrote", "unchanged", "would_write", "drift":
			continue
		}
		info, err := repo.Lstat(rel)
		if err != nil || !info.Mode().IsRegular() {
			return false
		}
	}
	return true
}

// retainLegacyCursorRulePendingUpgrade leaves an owned legacy
// `.cursor/rules/devcouncil.mdc` in place when the invoked `devmap` binary did
// not generate its scoped replacement rules, reporting that `devmap` needs an
// upgrade instead of deleting the only task-loop rule.
func retainLegacyCursorRulePendingUpgrade(repo *os.Root, receipt *Receipt) error {
	existing, _, err := readHookFile(repo, cursorRuleRel)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("%s: %w", cursorRuleRel, err)
	}
	if !isDevCouncilCursorRule(existing) {
		receipt.Files[cursorRuleRel] = "not_ours"
		receipt.Notes = append(receipt.Notes, cursorRuleRel+": not a rule this command wrote; left in place")
		return nil
	}
	receipt.Files[cursorRuleRel] = "needs_attention"
	receipt.Notes = append(receipt.Notes, cursorRuleRel+": retained because devmap did not generate "+
		cursorWorkflowRuleRel+" and "+cursorDevcouncilTasksRel+"; upgrade devmap to retire the legacy rule")
	return nil
}

// retireLegacyCursorRule safely removes an owned `.cursor/rules/devcouncil.mdc`
// left behind by earlier releases now that `devmap integrate cursor` owns the
// compact always-on rule (`.cursor/rules/devmap.mdc`) and scoped on-demand
// rules (`.cursor/rules/devmap-workflow.mdc` and `.cursor/rules/devcouncil-tasks.mdc`).
//
// A hand-written file that fails isDevCouncilCursorRule is never deleted or
// overwritten. An owned file with local edits is backed up beside itself
// before removal so no user text is lost.
func retireLegacyCursorRule(repo *os.Root, mode Mode, receipt *Receipt) error {
	existing, _, err := readHookFile(repo, cursorRuleRel)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("%s: %w", cursorRuleRel, err)
	}
	if !isDevCouncilCursorRule(existing) {
		receipt.Files[cursorRuleRel] = "not_ours"
		receipt.Notes = append(receipt.Notes, cursorRuleRel+": not a rule this command wrote; left in place")
		return nil
	}
	switch mode {
	case ModeCheck:
		receipt.Files[cursorRuleRel] = "drift"
		return nil
	case ModeDryRun:
		receipt.Files[cursorRuleRel] = "would_remove"
		return nil
	case ModeApply:
		if string(existing) != legacyCursorRule {
			backup, err := backupBeside(repo, cursorRuleRel, existing)
			if err != nil {
				return err
			}
			if receipt.Backups == nil {
				receipt.Backups = map[string]string{}
			}
			receipt.Backups[cursorRuleRel] = backup
		}
		if err := repo.Remove(cursorRuleRel); err != nil {
			return fmt.Errorf("%s: %w", cursorRuleRel, err)
		}
		receipt.Files[cursorRuleRel] = "removed"
		return nil
	}
	return fmt.Errorf("unknown mode %q", mode)
}

// isDevCouncilCursorRule recognises every wording of the rule this command has
// written: frontmatter whose description begins "DevCouncil", and a
// `# DevCouncil` heading in the body. Both the Python installer's
// "DevCouncil task loop and navigation" and the current wording carry them.
func isDevCouncilCursorRule(existing []byte) bool {
	text := string(existing)
	rest, ok := strings.CutPrefix(text, "---\n")
	if !ok {
		return false
	}
	front, body, ok := strings.Cut(rest, "\n---\n")
	if !ok {
		return false
	}
	described := false
	for _, line := range strings.Split(front, "\n") {
		if value, found := strings.CutPrefix(line, "description:"); found {
			described = strings.HasPrefix(strings.TrimSpace(value), "DevCouncil")
		}
	}
	return described && slices.Contains(strings.Split(body, "\n"), "# DevCouncil")
}

// mergeFunc folds the generated document into what is already on disk.
//
// A nil mergeFunc means the file may only be created: planWrite refuses to
// replace an existing file without one. A file this command owns outright
// passes replaceOwned, which says how to recognise it.
type mergeFunc func(existing, generated []byte) ([]byte, error)

// planWrite inspects and rewrites one host config named *relative to the
// repository root*.
//
// `rel` is never joined onto an absolute path here. It is resolved inside
// `repo` by readHookFile and writeRooted, which refuse a symlink at any
// component and bound the read at maxHostConfigBytes. Both are the helpers
// `integrate uninstall` uses: repository content chooses these filenames, so
// the read must not follow a link out of the checkout (which would copy an
// outside file's contents into the merged result) and the write must not
// land outside it.
func planWrite(repo *os.Root, rel string, content []byte, mode Mode, receipt *Receipt, merge mergeFunc) error {
	existing, _, err := readHookFile(repo, rel)
	exists := err == nil
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return fmt.Errorf("%s: %w", rel, err)
	}
	// Resolve what would actually land, once, so check and apply cannot
	// disagree about whether this file needs writing.
	want := content
	if exists && merge == nil && string(existing) != string(content) {
		// Fail closed: a file already on disk is someone's until a merge says
		// otherwise. Replacing it outright is how `.codex/config.toml` lost
		// every table in it.
		return fmt.Errorf("%s: exists and this command has no merge for it; refuse to replace a file it does not own", rel)
	}
	if merge != nil && exists {
		merged, mergeErr := merge(existing, content)
		if mergeErr != nil {
			return fmt.Errorf("%s: %w", rel, mergeErr)
		}
		want = merged
	}
	switch mode {
	case ModeCheck:
		if !exists {
			receipt.Files[rel] = "missing"
			return nil
		}
		// Compared against the merged result, not the generated document: a
		// file that already holds our entry beside three of someone else's is
		// current, and reporting it as drift would demand a rewrite that
		// changes nothing.
		if string(existing) == string(want) {
			receipt.Files[rel] = "unchanged"
		} else {
			receipt.Files[rel] = "drift"
		}
		return nil
	case ModeDryRun:
		receipt.Files[rel] = "would_write"
		return nil
	case ModeApply:
		if dir := path.Dir(rel); dir != "." {
			if err := repo.MkdirAll(dir, 0o755); err != nil {
				return fmt.Errorf("%s: %w", rel, err)
			}
		}
		// A file that exists and is about to change may carry lines its owner
		// added after this command wrote it; recognising it as ours is not
		// permission to lose them. The original is kept beside it and named in
		// the receipt.
		if exists && string(existing) != string(want) {
			backup, err := backupBeside(repo, rel, existing)
			if err != nil {
				return err
			}
			if receipt.Backups == nil {
				receipt.Backups = map[string]string{}
			}
			receipt.Backups[rel] = backup
		}
		if err := writeRooted(repo, rel, want, 0o644); err != nil {
			return fmt.Errorf("%s: %w", rel, err)
		}
		receipt.Files[rel] = "wrote"
		return nil
	}
	return fmt.Errorf("unknown mode %q", mode)
}

// backupBeside saves `content` next to `rel` under a name that cannot collide,
// and returns that name relative to the repository.
func backupBeside(repo *os.Root, rel string, content []byte) (string, error) {
	backup := rel + ".devcouncil-backup-" + rand.Text()
	if err := writeHookExclusive(repo, backup, content, 0o644); err != nil {
		return "", fmt.Errorf("%s: backing up before changing it: %w", rel, err)
	}
	return backup, nil
}

// writeRooted publishes `content` at `rel` inside `repo` atomically, through
// the same exclusive no-follow create the uninstall path uses. The rename is
// root-relative, so neither the temporary nor the final name can be redirected
// by a link planted between the check and the write.
func writeRooted(repo *os.Root, rel string, content []byte, perm os.FileMode) error {
	tmp := rel + ".devcouncil-tmp-" + rand.Text()
	if err := writeHookExclusive(repo, tmp, content, perm); err != nil {
		return err
	}
	if err := repo.Rename(tmp, rel); err != nil {
		return errors.Join(err, repo.Remove(tmp))
	}
	return nil
}
